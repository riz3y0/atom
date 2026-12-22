use super::*;
use crate::Res;
use std::io::Read;

/// Columns inside a panel's frame.
pub(super) fn columns() -> usize {
    terminal::size()
        .map_or(80, |s| usize::from(s.0))
        .saturating_sub(2)
        .clamp(20, 240)
}
pub(super) fn plain(s: &str, w: usize) -> Vec<String> {
    sanitize_raw(s)
        .lines()
        .flat_map(|l| wrap(&l.replace('\t', "    "), w))
        .collect()
}
type Ack = mpsc::Sender<Res<()>>;
impl Ui {
    pub(super) fn present(&mut self, view: crate::agent::Presentation, reply: Ack) {
        use crate::agent::Presentation::*;
        if self.ask.is_some() || self.reply.is_some() || self.panel.is_some() {
            let _ = reply.send(Err("User is viewing another panel. Leave it open.".into()));
            return;
        }
        let w = columns();
        match view {
            Preview(path) => return self.start_preview(&path, Some(reply)),
            Output => {
                if !self
                    .items
                    .iter()
                    .any(|i| matches!(&i.kind,Kind::Tool{name,done:Some(_),..} if name=="bash"))
                {
                    let _ = reply.send(Err("No completed shell output".into()));
                    return;
                }
                self.preview("");
            }
            Markdown(text) => {
                self.panel = Some(Panel::View {
                    title: "Model preview".into(),
                    rows: render_md(&sanitize_raw(&text), w),
                    top: 0,
                })
            }
            Workspace(file) => {
                if terminal::size().map_or(80, |s| s.0) < 84 {
                    let _ = reply.send(Err("Split view needs 84 columns".into()));
                    return;
                }
                self.workspace = Some(file);
                self.show_toast("Workspace · F4 close", false);
            }
            Timeline => {
                self.panel = Some(Panel::Timeline {
                    selected: 0,
                    confirm: false,
                })
            }
            Status => self.panel = Some(Panel::Session { top: 0 }),
            Context(text) => {
                self.panel = Some(Panel::View {
                    title: "Context".into(),
                    rows: plain(&text, w),
                    top: 0,
                })
            }
        }
        let _ = reply.send(Ok(()));
    }

    pub(super) fn finish_preview(
        &mut self,
        at: Instant,
        result: Res<Vec<String>>,
        reply: Option<Ack>,
    ) {
        let outcome = if self.preview_at == Some(at)
            && let Some(Panel::View { title, rows, .. }) = &mut self.panel
            && title == "Preview"
        {
            self.preview_at = None;
            match result {
                Ok(lines) => {
                    *rows = lines;
                    Ok(())
                }
                Err(e) => {
                    *rows = plain(&e, columns());
                    Err("Preview could not be rendered".into())
                }
            }
        } else {
            Err("Preview dismissed".into())
        };
        if let Some(tx) = reply {
            let _ = tx.send(outcome);
        }
    }

    pub(super) fn preview(&mut self, arg: &str) {
        let w = columns();
        if arg.is_empty() {
            let text = self
                .items
                .iter()
                .rev()
                .find_map(|i| match &i.kind {
                    Kind::Tool {
                        name,
                        done: Some((_, out)),
                        ..
                    } if name == "bash" => Some(out.as_str()),
                    _ => None,
                })
                .unwrap_or("Run !command first or use /preview PATH or URL");
            self.panel = Some(Panel::View {
                title: "Output".into(),
                rows: plain(text, w),
                top: 0,
            });
            return;
        }
        self.start_preview(arg, None);
    }

    fn start_preview(&mut self, arg: &str, reply: Option<Ack>) {
        let Some(tx) = self.tx.clone() else { return };
        let w = columns();
        let at = Instant::now();
        self.preview_at = Some(at);
        self.panel = Some(Panel::View {
            title: "Preview".into(),
            rows: vec!["Loading…".into()],
            top: 0,
        });
        let path = arg.to_string();
        let h = self.last_h.saturating_sub(4).clamp(3, 80);
        std::thread::spawn(move || {
            let lines = load(&path, w, h);
            let _ = tx.send(Msg::Preview(at, lines, reply));
        });
    }
}
fn load(path: &str, w: usize, h: usize) -> Res<Vec<String>> {
    if path.starts_with("https://") || path.starts_with("http://") {
        let data = crate::net::fetch(
            &serde_json::json!({"url":path}),
            &data_dir().join("previews"),
        )?;
        if let Some((_, file)) = data
            .strip_prefix(crate::media::MARK)
            .and_then(|s| s.split_once('\n'))
        {
            return local(file, w, h);
        }
        return Ok(plain(&data, w));
    }
    local(path, w, h)
}
fn local(path: &str, w: usize, h: usize) -> Res<Vec<String>> {
    let p = std::path::Path::new(path);
    if !p.is_file() {
        return Err("Expected a regular file".into());
    }
    let mut file = std::fs::File::open(p).map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    (&mut file)
        .take(8_388_609)
        .read_to_end(&mut buf)
        .map_err(|e| e.to_string())?;
    if buf.len() > 8_388_608 {
        return Err("Preview limit is 8 MiB".into());
    }
    if crate::media::sniff(&buf).is_some_and(|k| k.starts_with("image/")) {
        return raster(&buf, w, h);
    }
    let raw = String::from_utf8(buf).map_err(|_| "Unsupported binary file")?;
    let text = sanitize_raw(&raw);
    Ok(
        match p
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default()
            .to_lowercase()
            .as_str()
        {
            "md" | "markdown" => render_md(&text, w),
            "html" | "htm" => plain(&crate::net::html_text(&text), w),
            _ => plain(&text, w),
        },
    )
}
#[cfg(not(feature = "images"))]
fn raster(_: &[u8], _: usize, _: usize) -> Res<Vec<String>> {
    Err("Image previews are disabled in this build. Build with --features images.".into())
}
#[cfg(feature = "images")]
fn raster(data: &[u8], w: usize, h: usize) -> Res<Vec<String>> {
    let mut reader = image::ImageReader::new(std::io::Cursor::new(data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(96 << 20);
    reader.limits(limits);
    let source = reader
        .decode()
        .map_err(|e| format!("Cannot decode image · {e}"))?;
    let thumb = source
        .resize(w as u32, 2 * h as u32, image::imageops::FilterType::Nearest)
        .to_rgba8();
    let (tw, th) = thumb.dimensions();
    let (left, top) = ((w as u32 - tw) / 2, (2 * h as u32 - th) / 2);
    let pixel = |x: u32, y: u32| {
        let bg = [19_u8, 21, 27];
        if x < left || y < top || x >= left + tw || y >= top + th {
            return bg;
        }
        let p = thumb.get_pixel(x - left, y - top);
        let a = p[3] as u16;
        std::array::from_fn(|i| ((u16::from(p[i]) * a + u16::from(bg[i]) * (255 - a)) / 255) as u8)
    };
    Ok((0..h as u32)
        .map(|row| {
            let mut s = String::new();
            for x in 0..w as u32 {
                let a = pixel(x, row * 2);
                let b = pixel(x, row * 2 + 1);
                if color_enabled() {
                    s += &format!(
                        "\x1b[38;2;{};{};{}m\x1b[48;2;{};{};{}m▀",
                        a[0], a[1], a[2], b[0], b[1], b[2]
                    );
                } else {
                    let l = a.into_iter().chain(b).map(usize::from).sum::<usize>() / 6;
                    s.push(b" .:-=+*#%@"[l * 10 / 256] as char)
                }
            }
            s + RST
        })
        .collect())
}
#[cfg(all(test, feature = "images"))]
#[test]
fn raster_is_bounded_and_handles_missing_data() {
    let mut png = std::io::Cursor::new(Vec::new());
    image::DynamicImage::new_rgb8(5, 3)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let lines = raster(png.get_ref(), 20, 6).unwrap();
    assert_eq!(lines.len(), 6);
    assert!(lines.iter().all(|l| vis(l) == 20));
    assert!(raster(&png.get_ref()[..12], 20, 6).is_err());
}
