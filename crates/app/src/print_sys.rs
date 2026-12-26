//! Sending a laid-out job ([`print::Rendered`]) to a printer: GDI on
//! Windows (each row drawn at the same character cells as the preview and
//! the PDF), CUPS `lp` with the PDF elsewhere. Printer names come from the
//! system; the default printer is listed first.

use crate::print::Rendered;

/// Printers known to the system, the default one first.
pub fn printers() -> Vec<String> {
    imp::printers()
}

/// Prints `copies` copies of `job` on `printer`. Blocking: call it off the
/// UI thread. Errors are user messages.
pub fn print(job: &Rendered, printer: &str, copies: u32) -> Result<(), String> {
    if job.pages.is_empty() {
        return Err("No hay ninguna página que imprimir".into());
    }
    imp::print(job, printer, copies.clamp(1, 99))
}

#[cfg(windows)]
mod imp {
    use super::Rendered;
    use crate::print::GRAY;
    use eframe::egui::Color32;
    use windows_sys::Win32::Foundation::COLORREF;
    use windows_sys::Win32::Graphics::Gdi::{
        CreateDCW, CreateFontW, CreatePen, DeleteDC, DeleteObject, ExtTextOutW, GetDeviceCaps,
        LineTo, MoveToEx, SelectObject, SetBkMode, SetTextAlign, SetTextColor, HDC, LOGPIXELSX,
        LOGPIXELSY, PHYSICALOFFSETX, PHYSICALOFFSETY, PS_SOLID, TA_BASELINE, TA_LEFT, TRANSPARENT,
    };
    use windows_sys::Win32::Graphics::Printing::{
        EnumPrintersW, GetDefaultPrinterW, PRINTER_ENUM_CONNECTIONS, PRINTER_ENUM_LOCAL,
        PRINTER_INFO_4W,
    };
    use windows_sys::Win32::Storage::Xps::{EndDoc, EndPage, StartDocW, StartPage, DOCINFOW};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// SAFETY: `p` is a NUL-terminated UTF-16 string or null.
    unsafe fn from_wide(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let n = (0..).take_while(|&i| *p.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }

    fn default_printer() -> Option<String> {
        let mut n = 0u32;
        // SAFETY: size query with a null buffer, then a buffer of that size.
        unsafe {
            GetDefaultPrinterW(std::ptr::null_mut(), &mut n);
            if n == 0 {
                return None;
            }
            let mut buf = vec![0u16; n as usize];
            if GetDefaultPrinterW(buf.as_mut_ptr(), &mut n) == 0 {
                return None;
            }
            Some(from_wide(buf.as_ptr()))
        }
    }

    pub fn printers() -> Vec<String> {
        let flags = PRINTER_ENUM_LOCAL | PRINTER_ENUM_CONNECTIONS;
        let (mut need, mut count) = (0u32, 0u32);
        let mut out = Vec::new();
        // SAFETY: size query, then a buffer of `need` bytes holding `count`
        // PRINTER_INFO_4W records whose strings point into the buffer.
        unsafe {
            EnumPrintersW(
                flags,
                std::ptr::null(),
                4,
                std::ptr::null_mut(),
                0,
                &mut need,
                &mut count,
            );
            if need > 0 {
                let mut buf = vec![0u64; (need as usize).div_ceil(8)];
                if EnumPrintersW(
                    flags,
                    std::ptr::null(),
                    4,
                    buf.as_mut_ptr().cast(),
                    need,
                    &mut need,
                    &mut count,
                ) != 0
                {
                    let recs = buf.as_ptr().cast::<PRINTER_INFO_4W>();
                    for i in 0..count as usize {
                        out.push(from_wide((*recs.add(i)).pPrinterName));
                    }
                }
            }
        }
        if let Some(d) = default_printer() {
            out.retain(|p| *p != d);
            out.insert(0, d);
        }
        out
    }

    fn rgb(c: Color32) -> COLORREF {
        c.r() as u32 | (c.g() as u32) << 8 | (c.b() as u32) << 16
    }

    /// Device units of a printer DC: dots per point and the unprintable
    /// offset of the paper's top-left corner.
    #[derive(Clone, Copy)]
    struct Dev {
        sx: f32,
        sy: f32,
        ox: f32,
        oy: f32,
    }

    impl Dev {
        /// SAFETY: `dc` is a valid device context.
        unsafe fn of(dc: HDC) -> Dev {
            Dev {
                sx: GetDeviceCaps(dc, LOGPIXELSX as _) as f32 / 72.0,
                sy: GetDeviceCaps(dc, LOGPIXELSY as _) as f32 / 72.0,
                ox: GetDeviceCaps(dc, PHYSICALOFFSETX as _) as f32,
                oy: GetDeviceCaps(dc, PHYSICALOFFSETY as _) as f32,
            }
        }

        fn x(&self, pt: f32) -> i32 {
            (pt * self.sx - self.ox).round() as i32
        }

        fn y(&self, pt: f32) -> i32 {
            (pt * self.sy - self.oy).round() as i32
        }
    }

    /// Draws one text at the baseline `(x, y)` (points from the top-left of
    /// the paper), one character per cell.
    ///
    /// SAFETY: `dc` is a valid device context with the font selected.
    unsafe fn cells(dc: HDC, d: Dev, x: f32, y: f32, cell: f32, color: Color32, text: &str) {
        let w: Vec<u16> = text.encode_utf16().collect();
        if w.is_empty() {
            return;
        }
        // Advance per UTF-16 unit: surrogate pairs take one cell.
        let mut dx = Vec::with_capacity(w.len());
        let mut at = 0.0f32;
        let mut prev = d.x(x);
        for u in &w {
            if (0xD800..0xDC00).contains(u) {
                dx.push(0);
                continue;
            }
            at += cell;
            let next = d.x(x + at);
            dx.push(next - prev);
            prev = next;
        }
        SetTextColor(dc, rgb(color));
        ExtTextOutW(
            dc,
            d.x(x),
            d.y(y),
            0,
            std::ptr::null(),
            w.as_ptr(),
            w.len() as u32,
            dx.as_ptr(),
        );
    }

    /// Draws page `k` of `job` on `dc` (between StartPage and EndPage).
    ///
    /// SAFETY: `dc` is a valid device context.
    pub(super) unsafe fn draw_page(dc: HDC, job: &Rendered, k: usize) -> Result<(), String> {
        let (page, footer) = &job.pages[k];
        let d = Dev::of(dc);
        let g = &job.geom;
        let face = wide("Consolas");
        let font = CreateFontW(
            -((g.font * d.sy).round() as i32),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            1, // DEFAULT_CHARSET
            0,
            0,
            5,      // CLEARTYPE_QUALITY
            1 | 48, // FIXED_PITCH | FF_MODERN
            face.as_ptr(),
        );
        if font.is_null() {
            return Err("No se pudo crear la fuente de impresión".into());
        }
        let old = SelectObject(dc, font);
        SetBkMode(dc, TRANSPARENT as _);
        SetTextAlign(dc, TA_LEFT | TA_BASELINE);
        let top = g.margin;
        if job.opts.header {
            let (l, r) = &job.header;
            let y = top + 0.8 * g.line_h;
            cells(dc, d, g.margin, y, g.char_w, GRAY, l);
            let w = r.chars().count() as f32 * g.char_w;
            cells(dc, d, g.width - g.margin - w, y, g.char_w, GRAY, r);
            let pen = CreatePen(PS_SOLID, (0.5 * d.sy).round().max(1.0) as i32, rgb(GRAY));
            let old_pen = SelectObject(dc, pen);
            let ly = d.y(top + 1.4 * g.line_h);
            MoveToEx(dc, d.x(g.margin), ly, std::ptr::null_mut());
            LineTo(dc, d.x(g.width - g.margin), ly);
            SelectObject(dc, old_pen);
            DeleteObject(pen);
        }
        let body = g.body_top(&job.opts);
        let x0 = g.margin + job.gutter as f32 * g.char_w;
        for (i, row) in page.rows.iter().enumerate() {
            let y = body + (i as f32 + 0.8) * g.line_h;
            if let Some(n) = row.number {
                cells(dc, d, g.margin, y, g.char_w, GRAY, &job.number(n));
            }
            for r in &row.runs {
                let x = x0 + r.col as f32 * g.char_w;
                cells(dc, d, x, y, g.char_w, job.ink(r.kind), &r.text);
            }
        }
        if job.opts.footer {
            let w = footer.chars().count() as f32 * g.char_w;
            let y = g.height - g.margin - 0.4 * g.line_h;
            cells(dc, d, (g.width - w) / 2.0, y, g.char_w, GRAY, footer);
        }
        SelectObject(dc, old);
        DeleteObject(font);
        Ok(())
    }

    pub fn print(job: &Rendered, printer: &str, copies: u32) -> Result<(), String> {
        let driver = wide("WINSPOOL");
        let name = wide(printer);
        // SAFETY: printer DC created, used and deleted here; strings live
        // across the calls.
        unsafe {
            let dc = CreateDCW(
                driver.as_ptr(),
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
            );
            if dc.is_null() {
                return Err(format!("No se pudo abrir la impresora «{printer}»"));
            }
            let title = wide(&job.title);
            let di = DOCINFOW {
                cbSize: std::mem::size_of::<DOCINFOW>() as i32,
                lpszDocName: title.as_ptr(),
                lpszOutput: std::ptr::null(),
                lpszDatatype: std::ptr::null(),
                fwType: 0,
            };
            let mut res = Ok(());
            if StartDocW(dc, &di) <= 0 {
                res = Err(format!("La impresora «{printer}» no aceptó el trabajo"));
            } else {
                'copies: for _ in 0..copies {
                    for k in 0..job.pages.len() {
                        if StartPage(dc) <= 0 {
                            res = Err("Error al empezar una página".into());
                            break 'copies;
                        }
                        if let Err(e) = draw_page(dc, job, k) {
                            res = Err(e);
                            break 'copies;
                        }
                        if EndPage(dc) <= 0 {
                            res = Err("Error al terminar una página".into());
                            break 'copies;
                        }
                    }
                }
                EndDoc(dc);
            }
            DeleteDC(dc);
            res
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::display::PageSetup;
        use crate::print::{Job, PageGeom, PrintSettings, Titles};
        use myedit_core::Document;
        use windows_sys::Win32::Graphics::Gdi::CreateCompatibleDC;

        /// A page drawn on a memory DC (no printer involved).
        #[test]
        fn pages_draw_on_a_device_context() {
            let doc = Document::from_text("uno\tdos ñ €\n😀 tres\n");
            let opts = PrintSettings {
                line_numbers: true,
                ..Default::default()
            };
            let j = Job::new(
                &doc,
                0..doc.byte_len(),
                None,
                4,
                PageGeom::from_setup(&PageSetup::default()),
                opts,
                Titles {
                    name: "a.txt".into(),
                    date: "hoy".into(),
                },
            )
            .unwrap();
            let r = j.render(&doc, &[0]);
            // SAFETY: memory DC created and deleted here.
            unsafe {
                let dc = CreateCompatibleDC(std::ptr::null_mut());
                assert!(!dc.is_null());
                assert!(draw_page(dc, &r, 0).is_ok());
                DeleteDC(dc);
            }
            // Whatever is installed, the list has no duplicates.
            let p = printers();
            let mut d = p.clone();
            d.sort();
            d.dedup();
            assert_eq!(d.len(), p.len());
        }

        #[test]
        fn colours_are_gdi_order() {
            assert_eq!(rgb(Color32::from_rgb(1, 2, 3)), 0x030201);
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use super::Rendered;
    use std::io::Write;
    use std::process::{Command, Stdio};

    /// Printer names from `lpstat -e`, the default (`lpstat -d`) first.
    pub fn printers() -> Vec<String> {
        let run = |args: &[&str]| {
            Command::new("lpstat")
                .args(args)
                .stderr(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default()
        };
        let mut out: Vec<String> = run(&["-e"])
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect();
        let default = run(&["-d"])
            .lines()
            .find_map(|l| l.rsplit_once(": ").map(|(_, n)| n.trim().to_string()))
            .filter(|n| !n.is_empty() && out.contains(n));
        if let Some(d) = default {
            out.retain(|p| *p != d);
            out.insert(0, d);
        }
        out
    }

    pub fn print(job: &Rendered, printer: &str, copies: u32) -> Result<(), String> {
        let pdf = crate::print::pdf(job);
        let mut child = Command::new("lp")
            .args([
                "-d",
                printer,
                "-n",
                &copies.to_string(),
                "-t",
                &job.title,
                "-",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("No se pudo ejecutar «lp» (CUPS): {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(&pdf)
                .map_err(|e| format!("Error al enviar el trabajo a «lp»: {e}"))?;
        }
        let out = child
            .wait_with_output()
            .map_err(|e| format!("Error de «lp»: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "«lp» no aceptó el trabajo: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}
