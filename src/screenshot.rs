//! `org.freedesktop.impl.portal.Screenshot`: one picture of a monitor (or, when the app asks for
//! an interactive screenshot, of a window too), saved as a PNG that the app gets the URI of.
//!
//! The picture comes from the same `ext-image-copy-capture-v1` capture the ScreenCast side uses:
//! start a capture, wait for the first picture, stop it. Which source is shot:
//! - an interactive request shows the picker with every monitor and window,
//! - otherwise the only monitor, or, with several, the picker with the monitors (there is no
//!   single picture of a whole multi-monitor desktop here).
//!
//! Files go to `Screenshots/` inside the user's pictures directory.
//!
//! `PickColor` is not supported: it answers with response 2.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use zbus::zvariant::{ObjectPath, OwnedObjectPath, OwnedValue};
use zbus::{interface, ObjectServer};

use crate::dbus::{
    blocking, run_picker, value, Backend, Cancel, RequestObject, Results, RESPONSE_CANCELLED,
    RESPONSE_OK, RESPONSE_OTHER,
};
use crate::model::{self, ChoiceError, PixelFormat, Source};
use crate::wayland::CaptureEvent;

/// How long to wait for the compositor's first picture.
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Screenshot {
    pub backend: Arc<Backend>,
}

/// Why a screenshot was not taken.
enum Failure {
    Cancelled,
    Other(String),
}

#[interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    async fn screenshot(
        &self,
        handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, Results) {
        let interactive = options
            .get("interactive")
            .and_then(|v| v.downcast_ref::<bool>().ok())
            .unwrap_or(false);
        tracing::info!("Screenshot from {app_id:?} (interactive: {interactive})");

        // The request object lets the frontend cancel a picker that is still open.
        let cancel = Arc::new(Cancel::default());
        let request_path = OwnedObjectPath::from(handle);
        let _ = server
            .at(
                request_path.clone(),
                RequestObject {
                    cancel: cancel.clone(),
                },
            )
            .await;
        let outcome = take_screenshot(&self.backend, interactive, &cancel).await;
        let _ = server.remove::<RequestObject, _>(request_path).await;

        match outcome {
            Ok(uri) => {
                tracing::info!("Screenshot saved as {uri}");
                let mut results = Results::new();
                results.insert("uri".into(), value(uri));
                (RESPONSE_OK, results)
            }
            Err(Failure::Cancelled) => (RESPONSE_CANCELLED, Results::new()),
            Err(Failure::Other(why)) => {
                tracing::error!("Screenshot failed: {why}");
                (RESPONSE_OTHER, Results::new())
            }
        }
    }

    /// Picking a colour needs a pointer-driven picker that jff-portal does not have.
    fn pick_color(
        &self,
        _handle: ObjectPath<'_>,
        app_id: &str,
        _parent_window: &str,
        _options: HashMap<String, OwnedValue>,
    ) -> (u32, Results) {
        tracing::info!("PickColor from {app_id:?}: not supported");
        (RESPONSE_OTHER, Results::new())
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

async fn take_screenshot(
    backend: &Arc<Backend>,
    interactive: bool,
    cancel: &Arc<Cancel>,
) -> Result<String, Failure> {
    let wl = backend.wl.clone();
    let sources = blocking(move || wl.list_sources())
        .await
        .map_err(|e| Failure::Other(format!("{e:#}")))?;

    let types = if interactive {
        model::AVAILABLE_TYPES
    } else {
        model::TYPE_MONITOR
    };
    let entries = model::picker_entries(&sources, types);
    let index = match entries.as_slice() {
        [] => return Err(Failure::Other("nothing to take a picture of".into())),
        // A lone monitor needs no question, unless the app asked for the interactive kind.
        [(index, _)] if !interactive => *index,
        _ => {
            let chooser = backend.config.chooser.clone();
            let input = entries
                .iter()
                .map(|(_, line)| line.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let picker_cancel = cancel.clone();
            let output = blocking(move || run_picker(&chooser, &input, &picker_cancel))
                .await
                .map_err(Failure::Other)?;
            if cancel.is_cancelled() {
                return Err(Failure::Cancelled);
            }
            match model::parse_choice(&output, &entries, false) {
                Ok(chosen) => chosen[0],
                Err(ChoiceError::Cancelled) => return Err(Failure::Cancelled),
                Err(err) => {
                    return Err(Failure::Other(format!(
                        "rejected the picker's answer: {err:?}"
                    )))
                }
            }
        }
    };

    let source = sources[index].clone();
    let wl = backend.wl.clone();
    blocking(move || capture_to_file(&wl, source))
        .await
        .map_err(Failure::Other)
}

/// Capture one picture of `source`, write it as a PNG and return its `file://` URI.
fn capture_to_file(wl: &crate::wayland::Handle, source: Source) -> Result<String, String> {
    let is_window = matches!(source, Source::Window { .. });
    // Nobody reads these events: the capture lives only for this one picture.
    let (events_tx, _events_rx) = async_channel::unbounded::<CaptureEvent>();
    let started = wl
        .start(source, false, events_tx)
        .map_err(|e| format!("could not capture the source: {e:#}"))?;

    let deadline = Instant::now() + FIRST_FRAME_TIMEOUT;
    let picture = loop {
        let got = {
            let slot = started.frame.lock().unwrap_or_else(|e| e.into_inner());
            slot.as_ref()
                .map(|f| (f.width, f.height, f.stride, f.pixel, f.data.clone()))
        };
        if let Some(got) = got {
            break got;
        }
        if Instant::now() >= deadline {
            wl.stop(started.id);
            return Err("the compositor sent no picture".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    wl.stop(started.id);

    let (width, height, stride, pixel, data) = picture;
    // A monitor has no transparency, whatever the alpha byte says. A window keeps its own.
    let keep_alpha = is_window && pixel == PixelFormat::Bgra;
    let rows = model::bgrx_to_png_rows(
        &data,
        stride as usize,
        width as usize,
        height as usize,
        keep_alpha,
    );
    if rows.len() != width as usize * height as usize * if keep_alpha { 4 } else { 3 } {
        return Err("the picture was cut short".into());
    }

    let dir = screenshots_dir()?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| format!("could not create {}: {e}", dir.display()))?;
    let path = free_path(&dir, &file_stem());
    write_png(&path, width, height, keep_alpha, &rows)?;
    Ok(file_uri(&path))
}

fn write_png(path: &Path, width: u32, height: u32, alpha: bool, rows: &[u8]) -> Result<(), String> {
    let file = std::fs::File::create(path)
        .map_err(|e| format!("could not create {}: {e}", path.display()))?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(if alpha {
        png::ColorType::Rgba
    } else {
        png::ColorType::Rgb
    });
    encoder.set_depth(png::BitDepth::Eight);
    // Fast: a 4K picture should not keep the app waiting.
    encoder.set_compression(png::Compression::Fast);
    let result = encoder
        .write_header()
        .and_then(|mut writer| writer.write_image_data(rows))
        .map_err(|e| format!("could not write {}: {e}", path.display()));
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

/// `Screenshots` inside the pictures directory.
fn screenshots_dir() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .ok_or_else(|| "HOME is not set".to_string())?;
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let dirs = std::fs::read_to_string(config.join("user-dirs.dirs")).unwrap_or_default();
    let pictures = pictures_dir(&dirs, &home).unwrap_or_else(|| home.join("Pictures"));
    Ok(pictures.join("Screenshots"))
}

/// `XDG_PICTURES_DIR="$HOME/Pictures"` out of the text of `user-dirs.dirs`.
fn pictures_dir(text: &str, home: &Path) -> Option<PathBuf> {
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| l.starts_with("XDG_PICTURES_DIR="))?;
    let value = line.split_once('=')?.1.trim().trim_matches('"');
    let path = match value.strip_prefix("$HOME") {
        Some(rest) => home.join(rest.trim_start_matches('/')),
        None => PathBuf::from(value),
    };
    path.is_absolute().then_some(path)
}

/// `Screenshot from 2026-12-11 03-50-12`, in local time.
fn file_stem() -> String {
    // SAFETY: `time` takes a null pointer, `localtime_r` fills the struct it is given.
    let tm = unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "Screenshot from {:04}-{:02}-{:02} {:02}-{:02}-{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// `dir/stem.png`, or `dir/stem (2).png` and so on when that name is taken.
fn free_path(dir: &Path, stem: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.png"));
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}).png")))
        .find(|p| !p.exists())
        .expect("an endless range always has a free name")
}

/// `file:///path`, with everything but unreserved characters and `/` percent-encoded.
fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &b in path.as_os_str().as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(b as char);
        } else {
            uri.push_str(&format!("%{b:02X}"));
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_dir_reads_home_relative_and_absolute_values() {
        let home = Path::new("/home/neo");
        assert_eq!(
            pictures_dir("XDG_PICTURES_DIR=\"$HOME/Imagens\"\n", home),
            Some(PathBuf::from("/home/neo/Imagens"))
        );
        assert_eq!(
            pictures_dir("XDG_PICTURES_DIR=\"/data/pics\"\n", home),
            Some(PathBuf::from("/data/pics"))
        );
        assert_eq!(pictures_dir("XDG_MUSIC_DIR=\"$HOME/Music\"\n", home), None);
        assert_eq!(pictures_dir("XDG_PICTURES_DIR=\"pics\"\n", home), None);
    }

    #[test]
    fn uri_encodes_spaces_and_non_ascii() {
        assert_eq!(
            file_uri(Path::new("/home/neo/Pictures/Screenshot from 1.png")),
            "file:///home/neo/Pictures/Screenshot%20from%201.png"
        );
        assert_eq!(file_uri(Path::new("/tmp/á.png")), "file:///tmp/%C3%A1.png");
    }

    #[test]
    fn a_taken_name_gets_a_number() {
        let dir = std::env::temp_dir().join(format!("jff-portal-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(free_path(&dir, "a"), dir.join("a.png"));
        std::fs::write(dir.join("a.png"), b"").unwrap();
        assert_eq!(free_path(&dir, "a"), dir.join("a (2).png"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn png_rows_swap_to_rgb_and_keep_alpha_on_request() {
        // Two pixels, B G R A.
        let px = [1u8, 2, 3, 200, 4, 5, 6, 0];
        assert_eq!(
            model::bgrx_to_png_rows(&px, 8, 2, 1, false),
            [3, 2, 1, 6, 5, 4]
        );
        assert_eq!(
            model::bgrx_to_png_rows(&px, 8, 2, 1, true),
            [3, 2, 1, 200, 6, 5, 4, 0]
        );
        // A row that is not there is left out, not a panic.
        assert_eq!(model::bgrx_to_png_rows(&px, 8, 2, 2, false).len(), 6);
    }

    #[test]
    fn written_png_reads_back() {
        let dir = std::env::temp_dir().join(format!("jff-portal-png-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.png");
        let rows = model::bgrx_to_png_rows(&[1, 2, 3, 255, 4, 5, 6, 255], 8, 2, 1, false);
        write_png(&path, 2, 1, false, &rows).unwrap();
        let decoder = png::Decoder::new(std::fs::File::open(&path).unwrap());
        let mut reader = decoder.read_info().unwrap();
        let mut buf = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut buf).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(&buf[..6], &[3, 2, 1, 6, 5, 4]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
