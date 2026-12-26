//! Field-level differences between two snapshots of the settings (as
//! JSON), for the AI's settings guard (`MyEditApp::agent_guard_tick`): the
//! changes the user made while an unapproved AI command was settling are
//! recorded as a [`Patch`] and put back on top of the settings from before
//! the command, so only what the AI changed is undone.

use serde_json::Value;

/// Changed leaves: the path of object keys to each one and its new value
/// (`None`: the key was removed). Arrays and scalars are leaves.
pub type Patch = Vec<(Vec<String>, Option<Value>)>;

/// What changed from `a` to `b`.
pub fn diff(a: &Value, b: &Value) -> Patch {
    let mut out = Vec::new();
    walk(a, b, &mut Vec::new(), &mut out);
    out
}

fn walk(a: &Value, b: &Value, path: &mut Vec<String>, out: &mut Patch) {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for (k, va) in x {
                path.push(k.clone());
                match y.get(k) {
                    Some(vb) => walk(va, vb, path, out),
                    None => out.push((path.clone(), None)),
                }
                path.pop();
            }
            for (k, vb) in y {
                if !x.contains_key(k) {
                    path.push(k.clone());
                    out.push((path.clone(), Some(vb.clone())));
                    path.pop();
                }
            }
        }
        _ if a == b => {}
        _ => out.push((path.clone(), Some(b.clone()))),
    }
}

/// Applies `patch` to `v` in order (later entries win). Missing objects on
/// a path are created; a path through a non-object is skipped.
pub fn apply(v: &mut Value, patch: &Patch) {
    for (path, new) in patch {
        let Some((last, parents)) = path.split_last() else {
            if let Some(n) = new {
                *v = n.clone();
            }
            continue;
        };
        let mut cur = &mut *v;
        let mut ok = true;
        for k in parents {
            let Value::Object(m) = cur else {
                ok = false;
                break;
            };
            cur = m
                .entry(k.clone())
                .or_insert_with(|| Value::Object(Default::default()));
        }
        if !ok {
            continue;
        }
        if let Value::Object(m) = cur {
            match new {
                Some(n) => {
                    m.insert(last.clone(), n.clone());
                }
                None => {
                    m.remove(last);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn diff_and_apply_round_trip() {
        let a = json!({"x": 1, "w": {"size": [1, 2], "bar": false}, "gone": true});
        let b = json!({"x": 1, "w": {"size": [3, 4], "bar": false}, "new": "n"});
        let p = diff(&a, &b);
        assert_eq!(p.len(), 3, "{p:?}");
        let mut c = a.clone();
        apply(&mut c, &p);
        assert_eq!(c, b);
        assert!(diff(&b, &b).is_empty());
    }

    /// The user's change and the AI's change to different leaves of the
    /// same object: putting the user's patch on the old value keeps only
    /// the user's.
    #[test]
    fn only_the_users_leaves_are_kept() {
        let before = json!({"window": {"size": [800, 600], "favorites_bar": false}, "font": 14});
        let mid = json!({"window": {"size": [900, 700], "favorites_bar": false}, "font": 14});
        // The user resized the window (mid); the AI then turned the bar on.
        let user = diff(&before, &mid);
        let mut fin = before.clone();
        apply(&mut fin, &user);
        assert_eq!(
            fin,
            json!({"window": {"size": [900, 700], "favorites_bar": false}, "font": 14})
        );
    }

    #[test]
    fn apply_creates_missing_objects_and_removes_keys() {
        let mut v = json!({});
        apply(
            &mut v,
            &vec![
                (vec!["a".into(), "b".into()], Some(json!(1))),
                (vec!["c".into()], Some(json!(2))),
                (vec!["c".into()], None),
                (vec!["a".into(), "b".into(), "deep".into()], Some(json!(3))),
            ],
        );
        assert_eq!(v, json!({"a": {"b": 1}}));
    }
}
