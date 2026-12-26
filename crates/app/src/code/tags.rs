//! ctags fallback: a `tags` file found next to the document (or above it)
//! is loaded in the background and cached; without one, a `ctags`
//! executable on PATH indexes the current file (outline, symbols) or the
//! project ("Generar archivo de etiquetas").

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::time::SystemTime;

use myedit_lsp::ctags::{self, Tag};

type TagsResult = std::io::Result<Vec<Tag>>;

enum Job {
    /// Loading a tags file.
    Load(PathBuf, Receiver<TagsResult>),
    /// Running ctags on one file.
    File(PathBuf, Receiver<TagsResult>),
    /// `ctags -R` in a folder.
    Generate(PathBuf, Receiver<std::io::Result<PathBuf>>),
}

/// What to do once the tags are ready.
#[derive(Clone, Debug, PartialEq)]
pub enum Then {
    Definition { tab: u64, word: String },
    Picker,
    Outline { tab: u64 },
}

pub enum Done {
    Ready(Then),
    Message(String),
}

#[derive(Default)]
pub struct Tags {
    files: HashMap<PathBuf, (Option<SystemTime>, Arc<Vec<Tag>>)>,
    /// Tags of single documents (ctags run on them), by path.
    per_file: HashMap<PathBuf, (Option<SystemTime>, Arc<Vec<Tag>>)>,
    jobs: Vec<(Job, Option<Then>)>,
    ctags_exe: Option<Option<PathBuf>>,
}

fn mtime(p: &Path) -> Option<SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

impl Tags {
    pub fn ctags_exe(&mut self) -> Option<PathBuf> {
        self.ctags_exe
            .get_or_insert_with(|| {
                myedit_lsp::config::find_executable("ctags")
                    .or_else(|| myedit_lsp::config::find_executable("universal-ctags"))
            })
            .clone()
    }

    pub fn busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Tags of the `tags` file for `doc_path`, if it exists and is loaded;
    /// starts loading it otherwise (`then` runs when ready).
    pub fn project_tags(
        &mut self,
        doc_path: &Path,
        then: Option<Then>,
    ) -> Result<Arc<Vec<Tag>>, bool> {
        let Some(tf) = doc_path.parent().and_then(ctags::find_tags_file) else {
            return Err(false);
        };
        let mt = mtime(&tf);
        if let Some((t, v)) = self.files.get(&tf) {
            if *t == mt {
                return Ok(v.clone());
            }
        }
        if !self
            .jobs
            .iter()
            .any(|j| matches!(&j.0, Job::Load(p, _) if *p == tf))
        {
            let (tx, rx) = mpsc::channel();
            let p = tf.clone();
            let _ = std::thread::Builder::new()
                .name("myedit-tags".into())
                .spawn(move || {
                    let _ = tx.send(ctags::load(&p));
                });
            self.jobs.push((Job::Load(tf, rx), then));
        }
        Err(true)
    }

    /// Tags of one saved file via the ctags executable (started in the
    /// background when missing or outdated).
    pub fn file_tags(&mut self, path: &Path, then: Option<Then>) -> Option<Arc<Vec<Tag>>> {
        let mt = mtime(path);
        if let Some((t, v)) = self.per_file.get(path) {
            if *t == mt {
                return Some(v.clone());
            }
        }
        let exe = self.ctags_exe()?;
        if !self
            .jobs
            .iter()
            .any(|j| matches!(&j.0, Job::File(p, _) if p == path))
        {
            let (tx, rx) = mpsc::channel();
            let p = path.to_path_buf();
            let _ = std::thread::Builder::new()
                .name("myedit-ctags".into())
                .spawn(move || {
                    let _ = tx.send(ctags::run_on_file(&exe, &p));
                });
            self.jobs.push((Job::File(path.to_path_buf(), rx), then));
        }
        None
    }

    /// `ctags -R` in `root` (background).
    pub fn generate(&mut self, root: &Path) -> Result<(), String> {
        let exe = self
            .ctags_exe()
            .ok_or("No se encontró «ctags» en el PATH")?;
        if self.jobs.iter().any(|j| matches!(j.0, Job::Generate(..))) {
            return Err("Ya se está generando un archivo de etiquetas".into());
        }
        let (tx, rx) = mpsc::channel();
        let r = root.to_path_buf();
        let _ = std::thread::Builder::new()
            .name("myedit-ctags-r".into())
            .spawn(move || {
                let _ = tx.send(ctags::generate(&exe, &r));
            });
        self.jobs
            .push((Job::Generate(root.to_path_buf(), rx), None));
        Ok(())
    }

    /// Finished background work.
    pub fn poll(&mut self) -> Vec<Done> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < self.jobs.len() {
            let done = match &self.jobs[i].0 {
                Job::Load(p, rx) => rx.try_recv().ok().map(|r| match r {
                    Ok(v) => {
                        self.files.insert(p.clone(), (mtime(p), Arc::new(v)));
                        None
                    }
                    Err(e) => Some(format!("No se pudo leer «{}»: {e}", p.display())),
                }),
                Job::File(p, rx) => rx.try_recv().ok().map(|r| match r {
                    Ok(v) => {
                        self.per_file.insert(p.clone(), (mtime(p), Arc::new(v)));
                        None
                    }
                    Err(e) => Some(format!("ctags falló: {e}")),
                }),
                Job::Generate(root, rx) => rx.try_recv().ok().map(|r| match r {
                    Ok(p) => Some(format!("Etiquetas generadas en {}", p.display())),
                    Err(e) => Some(format!("ctags -R en {} falló: {e}", root.display())),
                }),
            };
            match done {
                Some(msg) => {
                    let (_, then) = self.jobs.remove(i);
                    match msg {
                        Some(m) => out.push(Done::Message(m)),
                        None => {
                            if let Some(t) = then {
                                out.push(Done::Ready(t));
                            }
                        }
                    }
                }
                None => i += 1,
            }
        }
        out
    }
}

/// Tags named `word`, those in `prefer` (the current file) first.
pub fn matching<'a>(tags: &'a [Tag], word: &str, prefer: Option<&Path>) -> Vec<&'a Tag> {
    let mut v: Vec<&Tag> = tags.iter().filter(|t| t.name == word).collect();
    v.sort_by_key(|t| Some(t.file.as_path()) != prefer);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_file_loads_in_background() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("tags"), "uno\ta.rs\t3;\"\tf\n").unwrap();
        let doc = d.path().join("a.rs");
        let mut t = Tags::default();
        let then = Then::Definition {
            tab: 1,
            word: "uno".into(),
        };
        assert!(matches!(
            t.project_tags(&doc, Some(then.clone())),
            Err(true)
        ));
        let t0 = std::time::Instant::now();
        let done = loop {
            let d = t.poll();
            if !d.is_empty() {
                break d;
            }
            assert!(t0.elapsed().as_secs() < 10);
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        assert!(matches!(&done[0], Done::Ready(x) if *x == then));
        let tags = t.project_tags(&doc, None).unwrap();
        assert_eq!(matching(&tags, "uno", None).len(), 1);
        assert!(matches!(
            Tags::default().project_tags(&PathBuf::from("/nonexistent/zz/a.rs"), None),
            Err(false)
        ));
    }
}
