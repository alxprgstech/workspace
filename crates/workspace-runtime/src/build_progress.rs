//! Safe projection of BuildKit plain progress. Raw command lines, package
//! names, paths, URLs and environment are never propagated out of the reader.
use tokio::io::{AsyncRead, AsyncReadExt};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BuildEvent {
    pub phase: &'static str,
    pub message: &'static str,
    pub step: Option<u16>,
}

impl BuildEvent {
    pub fn new(phase: &'static str, message: &'static str) -> Self {
        Self {
            phase,
            message,
            step: None,
        }
    }
}

fn classify(line: &[u8]) -> Option<BuildEvent> {
    let line = std::str::from_utf8(line).ok()?.trim().strip_prefix('#')?;
    let (number, payload) = line.split_once(' ')?;
    let step = number.parse::<u16>().ok()?;
    let payload = payload.to_ascii_lowercase();
    let (phase, message) = if payload.contains("no space left on device") {
        ("building", "disk_full")
    } else if payload.contains("checksum")
        && (payload.contains("failed")
            || payload.contains("mismatch")
            || payload.contains("did not match"))
    {
        ("building", "checksum_failed")
    } else if payload.contains("failed to fetch") || payload.contains("could not resolve") {
        ("building", "download_failed")
    } else if payload.contains("error:") {
        ("building", "step_failed")
    } else if payload.starts_with("importing to docker") || payload.starts_with("loading to docker")
    {
        ("loading", "loading_image")
    } else if payload.starts_with("exporting ") || payload == "exporting" {
        ("exporting", "exporting_image")
    } else if payload.contains("mcr.microsoft.com/playwright")
        && (payload.contains("load metadata") || payload.starts_with('['))
    {
        ("building", "resolving_browser_image")
    } else if payload.starts_with("extracting sha256:") || payload.starts_with("sha256:") {
        ("building", "transferring_image_layer")
    } else if payload.contains("downloading chromium") || payload.contains("downloading chrome") {
        ("building", "downloading_browser")
    } else if payload.contains("verifying browser archive checksum") {
        ("building", "installing_browser")
    } else if payload.contains("installing dependencies") || payload.contains("apt-get install") {
        ("building", "installing_packages")
    } else if payload.contains("playwright") && payload.contains("install") {
        ("building", "installing_browser")
    } else if payload.starts_with("cached") {
        ("building", "step_cached")
    } else if payload.starts_with("done") {
        ("building", "step_finished")
    } else if payload.starts_with('[') {
        ("building", "step_started")
    } else {
        return None;
    };
    Some(BuildEvent {
        phase,
        message,
        step: Some(step),
    })
}

// Fixed buffers even for unterminated or adversarial binary/long output.
// Overlong lines are skipped in their entirety rather than leaking fragments.
pub(crate) async fn drain<R: AsyncRead + Unpin>(
    mut reader: R,
    emit: &(impl Fn(BuildEvent) + Sync),
) -> std::io::Result<()> {
    let mut chunk = [0; 4096];
    let mut line = Vec::with_capacity(2048);
    let mut overflow = false;
    let mut last_event = None;
    let mut last_emit = tokio::time::Instant::now();
    // Layer transfers can repeat a line many times per second. Publish the
    // change immediately but bound duplicate events and refresh quiet stages
    // only when the process actually emits more bytes.
    let mut publish = |event: BuildEvent| {
        if last_event != Some(event) || last_emit.elapsed() >= std::time::Duration::from_secs(10) {
            emit(event);
            last_event = Some(event);
            last_emit = tokio::time::Instant::now();
        }
    };
    let mut last_activity = tokio::time::Instant::now();
    loop {
        let n = reader.read(&mut chunk).await?;
        for &b in &chunk[..n] {
            if b == b'\n' || b == b'\r' {
                if !overflow && let Some(e) = classify(&line) {
                    publish(e);
                }
                overflow = false;
                line.clear();
            } else if line.len() < 2048 {
                line.push(b);
            } else {
                overflow = true;
            }
        }
        if n > 0 && last_activity.elapsed() >= std::time::Duration::from_secs(10) {
            emit(BuildEvent::new("building", "builder_output"));
            last_activity = tokio::time::Instant::now();
        }
        if n == 0 {
            if !overflow && let Some(e) = classify(&line) {
                publish(e);
            }
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn checksum_pinned_browser_download_has_closed_progress_events() {
        let start = classify(b"#9 1.0 Downloading Chromium verified archive").unwrap();
        assert_eq!(start.message, "downloading_browser");
        let verify = classify(b"#9 2.0 Verifying browser archive checksum").unwrap();
        assert_eq!(verify.message, "installing_browser");
        let failure = classify(b"#9 2.1 sha256sum: computed checksum did NOT match").unwrap();
        assert_eq!(failure.message, "checksum_failed");
    }

    #[tokio::test]
    async fn logs_are_live_bounded_and_do_not_echo_raw_output() {
        let (mut w, r) = tokio::io::duplex(128);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            drain(r, &|e| {
                tx.send(e).unwrap();
            })
            .await
        });
        use tokio::io::AsyncWriteExt;
        w.write_all(b"#7 0.1 Downloading Chromium from https://secret.invalid/token\n")
            .await
            .unwrap();
        let event = rx.recv().await.unwrap();
        assert_eq!(
            (event.step, event.message),
            (Some(7), "downloading_browser")
        );
        w.write_all(&vec![b'X'; 8192]).await.unwrap();
        w.write_all(b"#8 ERROR: /private\n#4 exporting to docker image\n#4 loading to docker")
            .await
            .unwrap();
        drop(w);
        task.await.unwrap().unwrap();
        assert_eq!(rx.recv().await.unwrap().phase, "exporting");
        assert_eq!(rx.recv().await.unwrap().phase, "loading");
        assert!(rx.recv().await.is_none());
    }
}
