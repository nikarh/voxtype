//! imtype-based text output
//!
//! [imtype](https://github.com/nikarh/imtype) is a daemon that types into the
//! focused Wayland window through `zwp_input_method_v2`, where the field
//! takes an input method, and through a virtual keyboard of its own where it
//! does not. Besides text and keys it can show a *preedit*: underlined,
//! provisional text that the next preedit or text replaces. Streaming
//! sessions show partials as one through [`super::Preedit`] (see
//! [`super::streaming`]), so a revised partial needs no backspaces.
//!
//! Requests and replies are JSON lines over a unix socket,
//! `$IMTYPE_SOCKET` or `$XDG_RUNTIME_DIR/imtype-<display>.sock`; each reply
//! comes once the compositor has processed the request. One connection is
//! kept for the daemon's lifetime and reopened when it drops. When nothing
//! answers, `imtype status` starts the daemon.

use super::{Preedit, TextOutput};
use crate::error::OutputError;
use serde::Deserialize;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::Mutex;

/// How long a reply may take. imtype replies once the compositor processed
/// the request, which is milliseconds; this only bounds a hung daemon.
const REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// The connection to the daemon, with the socket it was opened on.
static CONNECTION: Mutex<Option<(PathBuf, BufReader<UnixStream>)>> = Mutex::const_new(None);

/// A preedit is showing: the last preedit request put text up and no text
/// or empty preedit replaced it since.
static PREEDIT_SHOWN: AtomicBool = AtomicBool::new(false);

/// How a request reached the focused window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Via {
    /// The focused field takes text from an input method.
    InputMethod,
    /// imtype's own virtual keyboard.
    Keyboard,
    /// Nothing was sent: a preedit with no input method to show it.
    Nothing,
}

#[derive(Debug, Deserialize)]
struct Reply {
    ok: bool,
    via: Option<Via>,
    error: Option<String>,
}

/// The daemon's socket for the current environment.
pub fn socket_path() -> Option<PathBuf> {
    socket_path_with_env(|name| std::env::var(name).ok())
}

fn socket_path_with_env<F>(get: F) -> Option<PathBuf>
where
    F: Fn(&str) -> Option<String>,
{
    let set = |name| get(name).filter(|v: &String| !v.is_empty());
    if let Some(socket) = set("IMTYPE_SOCKET") {
        return Some(PathBuf::from(socket));
    }
    let runtime = set("XDG_RUNTIME_DIR")?;
    let display = set("WAYLAND_DISPLAY")?;
    let display = Path::new(&display)
        .file_name()?
        .to_string_lossy()
        .into_owned();
    Some(Path::new(&runtime).join(format!("imtype-{display}.sock")))
}

/// The imtype binary: on PATH, or in ~/.local/bin, which a user service's
/// PATH often lacks.
pub fn binary() -> Option<PathBuf> {
    which::which("imtype").ok().or_else(|| {
        let local = dirs::home_dir()?.join(".local/bin/imtype");
        local.is_file().then_some(local)
    })
}

/// Run `imtype status`, which starts the daemon when none runs.
async fn start_daemon() -> Result<(), OutputError> {
    let binary = binary().ok_or_else(|| {
        OutputError::InjectionFailed(
            "imtype is not installed (not on PATH or in ~/.local/bin)".into(),
        )
    })?;
    let status = tokio::time::timeout(
        REPLY_TIMEOUT,
        tokio::process::Command::new(&binary)
            .arg("status")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status(),
    )
    .await
    .map_err(|_| OutputError::InjectionFailed("imtype status timed out".into()))?
    .map_err(|e| OutputError::InjectionFailed(format!("imtype status: {e}")))?;
    if !status.success() {
        return Err(OutputError::InjectionFailed(format!(
            "imtype status failed: {status}"
        )));
    }
    Ok(())
}

async fn connect(path: &Path) -> Result<BufReader<UnixStream>, OutputError> {
    match UnixStream::connect(path).await {
        Ok(stream) => Ok(BufReader::new(stream)),
        Err(_) => {
            tracing::debug!("imtype: no daemon on {}, starting one", path.display());
            start_daemon().await?;
            let stream = UnixStream::connect(path).await.map_err(|e| {
                OutputError::InjectionFailed(format!("imtype: {}: {e}", path.display()))
            })?;
            Ok(BufReader::new(stream))
        }
    }
}

async fn exchange(conn: &mut BufReader<UnixStream>, line: &str) -> std::io::Result<String> {
    conn.get_mut().write_all(line.as_bytes()).await?;
    let mut reply = String::new();
    let read = tokio::time::timeout(REPLY_TIMEOUT, conn.read_line(&mut reply))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no reply"))??;
    if read == 0 {
        return Err(std::io::ErrorKind::UnexpectedEof.into());
    }
    Ok(reply)
}

/// Send one request and wait for its reply, reconnecting once if the
/// connection dropped (the daemon exits after a while without requests).
async fn request(path: &Path, request: serde_json::Value) -> Result<Via, OutputError> {
    let mut line = request.to_string();
    line.push('\n');
    let mut connection = CONNECTION.lock().await;
    let mut last_error = None;
    for _ in 0..2 {
        let conn = match connection.as_mut() {
            Some((open, conn)) if open == path => conn,
            _ => {
                let conn = connect(path).await?;
                &mut connection.insert((path.to_path_buf(), conn)).1
            }
        };
        match exchange(conn, &line).await {
            Ok(reply) => {
                let reply: Reply = serde_json::from_str(&reply).map_err(|e| {
                    OutputError::InjectionFailed(format!("imtype: bad reply {reply:?}: {e}"))
                })?;
                if !reply.ok {
                    return Err(OutputError::InjectionFailed(format!(
                        "imtype: {}",
                        reply.error.unwrap_or_default()
                    )));
                }
                return Ok(reply.via.unwrap_or(Via::Keyboard));
            }
            Err(e) => {
                tracing::debug!("imtype: connection lost ({e}), reconnecting");
                *connection = None;
                last_error = Some(e);
            }
        }
    }
    Err(OutputError::InjectionFailed(format!(
        "imtype: {}",
        last_error.map(|e| e.to_string()).unwrap_or_default()
    )))
}

fn require_socket() -> Result<PathBuf, OutputError> {
    socket_path().ok_or_else(|| {
        OutputError::InjectionFailed(
            "imtype: neither IMTYPE_SOCKET nor XDG_RUNTIME_DIR and WAYLAND_DISPLAY are set".into(),
        )
    })
}

async fn send_text(path: &Path, text: &str) -> Result<Via, OutputError> {
    let via = request(path, json!({"type": "text", "text": text})).await?;
    // A text request replaces any preedit.
    PREEDIT_SHOWN.store(false, Ordering::SeqCst);
    Ok(via)
}

async fn send_preedit(path: &Path, text: &str) -> Result<Via, OutputError> {
    let result = request(path, json!({"type": "preedit", "text": text})).await;
    let shown = matches!(result, Ok(Via::InputMethod)) && !text.is_empty();
    // On a failure, assume the previous one may still be up.
    if result.is_ok() {
        PREEDIT_SHOWN.store(shown, Ordering::SeqCst);
    }
    result
}

async fn send_key(path: &Path, key: &str, modifiers: &[&str]) -> Result<Via, OutputError> {
    request(
        path,
        json!({"type": "key", "key": key, "modifiers": modifiers}),
    )
    .await
}

/// imtype's preedit, through the socket its [`ImtypeOutput`] uses.
pub struct ImtypePreedit {
    /// The daemon's socket; `None` resolves it from the environment.
    socket: Option<PathBuf>,
}

impl ImtypePreedit {
    fn socket(&self) -> Result<PathBuf, OutputError> {
        match &self.socket {
            Some(socket) => Ok(socket.clone()),
            None => require_socket(),
        }
    }
}

#[async_trait::async_trait]
impl Preedit for ImtypePreedit {
    /// Not shown when imtype replies [`Via::Nothing`]: the field has no
    /// input method.
    async fn set_preedit(&self, text: &str) -> Result<bool, OutputError> {
        Ok(send_preedit(&self.socket()?, text).await? == Via::InputMethod)
    }

    async fn clear_preedit(&self) {
        if !PREEDIT_SHOWN.load(Ordering::SeqCst) {
            return;
        }
        if let Err(e) = self.set_preedit("").await {
            tracing::warn!("imtype: could not remove the preedit: {}", e);
        }
    }

    async fn commit(&self, text: &str) -> Result<(), OutputError> {
        send_text(&self.socket()?, text).await.map(|_| ())
    }

    async fn backspaces(&self, count: usize) -> bool {
        let Ok(path) = self.socket() else {
            return false;
        };
        for _ in 0..count {
            if let Err(e) = send_key(&path, "BackSpace", &[]).await {
                tracing::debug!("imtype: BackSpace failed: {}", e);
                return false;
            }
        }
        true
    }
}

/// imtype-based text output
pub struct ImtypeOutput {
    /// Whether to send Enter key after output
    auto_submit: bool,
    /// Text to append after transcription (before auto_submit)
    append_text: Option<String>,
    /// Convert newlines to Shift+Enter (for apps where Enter submits)
    shift_enter_newlines: bool,
    /// The daemon's socket; `None` resolves it from the environment.
    socket: Option<PathBuf>,
}

impl ImtypeOutput {
    /// Create a new imtype output
    pub fn new(auto_submit: bool, append_text: Option<String>, shift_enter_newlines: bool) -> Self {
        Self {
            auto_submit,
            append_text,
            shift_enter_newlines,
            socket: None,
        }
    }

    fn socket(&self) -> Result<PathBuf, OutputError> {
        match &self.socket {
            Some(socket) => Ok(socket.clone()),
            None => require_socket(),
        }
    }

    async fn type_text(&self, path: &Path, text: &str) -> Result<(), OutputError> {
        if text.is_empty() {
            return Ok(());
        }
        match send_text(path, text).await? {
            Via::Nothing => Err(OutputError::InjectionFailed(
                "imtype: the text reached nothing".into(),
            )),
            _ => Ok(()),
        }
    }
}

#[async_trait::async_trait]
impl TextOutput for ImtypeOutput {
    async fn output(&self, text: &str) -> Result<(), OutputError> {
        if text.is_empty() {
            return Ok(());
        }
        let path = self.socket()?;

        if self.shift_enter_newlines && text.contains('\n') {
            let segments: Vec<&str> = text.split('\n').collect();
            for (i, segment) in segments.iter().enumerate() {
                self.type_text(&path, segment).await?;
                if i < segments.len() - 1 {
                    send_key(&path, "Return", &["shift"]).await?;
                }
            }
        } else {
            self.type_text(&path, text).await?;
        }

        if let Some(ref append) = self.append_text {
            self.type_text(&path, append).await?;
        }

        if self.auto_submit {
            send_key(&path, "Return", &[]).await?;
        }

        Ok(())
    }

    async fn is_available(&self) -> bool {
        let Ok(path) = self.socket() else {
            return false;
        };
        match request(&path, json!({"type": "status"})).await {
            Ok(_) => true,
            Err(e) => {
                tracing::debug!("imtype not available: {}", e);
                false
            }
        }
    }

    fn name(&self) -> &'static str {
        "imtype"
    }

    fn preedit(&self) -> Option<Arc<dyn Preedit>> {
        Some(Arc::new(ImtypePreedit {
            socket: self.socket.clone(),
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::collections::HashMap;
    use tokio::net::UnixListener;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn socket_path_follows_the_environment() {
        assert_eq!(
            socket_path_with_env(env(&[
                ("IMTYPE_SOCKET", "/tmp/x.sock"),
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("WAYLAND_DISPLAY", "wayland-1"),
            ])),
            Some(PathBuf::from("/tmp/x.sock"))
        );
        assert_eq!(
            socket_path_with_env(env(&[
                ("XDG_RUNTIME_DIR", "/run/user/1000"),
                ("WAYLAND_DISPLAY", "/run/user/1000/wayland-1"),
            ])),
            Some(PathBuf::from("/run/user/1000/imtype-wayland-1.sock"))
        );
        assert_eq!(
            socket_path_with_env(env(&[("XDG_RUNTIME_DIR", "/run/user/1000")])),
            None
        );
    }

    /// Serializes the tests that share the process-wide connection and
    /// preedit flag.
    pub(crate) static SERIAL: Mutex<()> = Mutex::const_new(());

    /// A fake daemon: records every request and answers with `reply`,
    /// which picks the reply line for a request.
    pub(crate) struct FakeDaemon {
        pub path: PathBuf,
        pub requests: std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
        _dir: tempfile::TempDir,
    }

    impl FakeDaemon {
        pub fn start(reply: fn(&serde_json::Value) -> String) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("imtype.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let log = requests.clone();
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let log = log.clone();
                    tokio::spawn(async move {
                        let mut stream = BufReader::new(stream);
                        let mut line = String::new();
                        while stream.read_line(&mut line).await.unwrap_or(0) > 0 {
                            let value: serde_json::Value = serde_json::from_str(&line).unwrap();
                            let answer = reply(&value);
                            log.lock().unwrap().push(value);
                            stream
                                .get_mut()
                                .write_all(format!("{answer}\n").as_bytes())
                                .await
                                .unwrap();
                            line.clear();
                        }
                    });
                }
            });
            Self {
                path,
                requests,
                _dir: dir,
            }
        }

        pub fn take(&self) -> Vec<serde_json::Value> {
            std::mem::take(&mut *self.requests.lock().unwrap())
        }
    }

    pub(crate) fn input_method(_: &serde_json::Value) -> String {
        r#"{"ok":true,"via":"input-method"}"#.to_string()
    }

    #[tokio::test]
    async fn output_sends_text_newlines_and_enter() {
        let _serial = SERIAL.lock().await;
        let daemon = FakeDaemon::start(input_method);
        let mut output = ImtypeOutput::new(true, Some(" ".into()), true);
        output.socket = Some(daemon.path.clone());

        assert!(output.is_available().await);
        output.output("one\ntwo").await.unwrap();
        assert_eq!(
            daemon.take(),
            vec![
                json!({"type": "status"}),
                json!({"type": "text", "text": "one"}),
                json!({"type": "key", "key": "Return", "modifiers": ["shift"]}),
                json!({"type": "text", "text": "two"}),
                json!({"type": "text", "text": " "}),
                json!({"type": "key", "key": "Return", "modifiers": []}),
            ]
        );
    }

    #[tokio::test]
    async fn failed_reply_is_an_error() {
        let _serial = SERIAL.lock().await;
        let daemon = FakeDaemon::start(|_| r#"{"ok":false,"error":"no seat"}"#.to_string());
        let mut output = ImtypeOutput::new(false, None, false);
        output.socket = Some(daemon.path.clone());
        let error = output.output("hi").await.unwrap_err();
        assert!(error.to_string().contains("no seat"), "{error}");
    }

    #[tokio::test]
    async fn reconnects_after_the_daemon_drops_the_connection() {
        let _serial = SERIAL.lock().await;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("imtype.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // Answers one request per connection, then closes it, as a daemon
        // that exited and was started again would.
        tokio::spawn(async move {
            for via in ["input-method", "keyboard"] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                let reply = format!("{{\"ok\":true,\"via\":\"{via}\"}}\n");
                stream.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        });
        assert_eq!(send_text(&path, "a").await.unwrap(), Via::InputMethod);
        assert_eq!(send_text(&path, "b").await.unwrap(), Via::Keyboard);
    }

    #[tokio::test]
    async fn preedit_flag_tracks_what_is_showing() {
        let _serial = SERIAL.lock().await;
        let daemon = FakeDaemon::start(|request| {
            if request["text"] == "plain" {
                r#"{"ok":true,"via":"nothing"}"#.to_string()
            } else {
                r#"{"ok":true,"via":"input-method"}"#.to_string()
            }
        });
        send_preedit(&daemon.path, "wor").await.unwrap();
        assert!(PREEDIT_SHOWN.load(Ordering::SeqCst));
        send_text(&daemon.path, "word").await.unwrap();
        assert!(!PREEDIT_SHOWN.load(Ordering::SeqCst));
        assert_eq!(
            send_preedit(&daemon.path, "plain").await.unwrap(),
            Via::Nothing
        );
        assert!(!PREEDIT_SHOWN.load(Ordering::SeqCst));
    }
}
