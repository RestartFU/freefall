//! Follows the user's own mute state through Discord's local RPC socket, so the microphone
//! can stay closed to Skydive while people on Discord are being spoken to.
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::watch,
    time::timeout,
};

pub const DEVELOPER_PAGE: &str = "https://discord.com/developers/applications";
/// Must be registered in the user's Discord application. Nothing listens on it, since the
/// code comes back over the local socket.
pub const REDIRECT: &str = "http://localhost";
const TOKEN_URL: &str = "https://discord.com/api/oauth2/token";
const SCOPES: [&str; 2] = ["rpc", "rpc.voice.read"];
const REPLY: Duration = Duration::from_secs(10);
const APPROVAL: Duration = Duration::from_secs(120);
const RETRY: Duration = Duration::from_secs(3);
/// Length of the secrets Discord hands out, to explain a mistyped one.
const SECRET_LENGTH: usize = 32;
const MAX_FRAME: usize = 4 * 1024 * 1024;

/// Whether microphone audio may leave the computer. Open unless something controls it.
#[derive(Clone, Debug, Default)]
pub struct Gate(Option<watch::Receiver<bool>>, bool);

impl Gate {
    pub fn new(open: watch::Receiver<bool>) -> Self {
        Self(Some(open), false)
    }

    /// The current state. The next `changed` reports only what happens after this call.
    pub fn open(&mut self) -> bool {
        self.0.as_mut().is_none_or(|rx| *rx.borrow_and_update())
    }

    /// Waits for a change. A gate whose owner is gone stays closed.
    pub async fn changed(&mut self) -> bool {
        let Some(rx) = &mut self.0 else {
            return std::future::pending().await;
        };
        if rx.changed().await.is_ok() {
            return *rx.borrow_and_update();
        }
        // Reported once. Waiting on the dead channel again would spin.
        if std::mem::replace(&mut self.1, true) {
            return std::future::pending().await;
        }
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    /// Discord is showing its permission window.
    Approve,
    Muted,
    Unmuted,
    /// Discord is closed or not answering. Tried again until it works.
    Waiting,
    /// Needs the user.
    Failed(String),
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub client_id: String,
    pub client_secret: String,
    access_token: String,
    refresh_token: String,
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        Some(crate::memory::path()?.with_file_name("discord.json"))
    }

    pub fn load(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(data) => {
                serde_json::from_slice(&data).with_context(|| format!("Parsing {}", path.display()))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("Reading {}", path.display())),
        }
    }

    /// The file holds secrets. `NamedTempFile` is readable by the user only.
    pub fn save(&self, path: &Path) -> Result<()> {
        let dir = path.parent().context("Invalid Discord settings path")?;
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(self)?)?;
        file.as_file().sync_all()?;
        file.persist(path)
            .with_context(|| format!("Saving {}", path.display()))?;
        Ok(())
    }

    pub fn ready(&self) -> bool {
        !self.client_id.is_empty() && !self.client_secret.is_empty()
    }

    pub fn set_application(&mut self, id: &str, secret: &str) -> Result<()> {
        let (id, secret) = (id.trim(), secret.trim());
        ensure!(
            (15..=25).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_digit()),
            "The Client ID is a long number"
        );
        ensure!(!secret.is_empty(), "Paste the Client Secret too");
        *self = Self {
            enabled: self.enabled,
            client_id: id.into(),
            client_secret: secret.into(),
            ..Self::default()
        };
        Ok(())
    }
}

/// Retrying cannot help with these: the user has to change something.
#[derive(Debug)]
struct NeedsUser(String);

impl std::fmt::Display for NeedsUser {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NeedsUser {}

struct Rpc<S> {
    stream: S,
    nonce: u64,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Rpc<S> {
    async fn send(&mut self, op: u32, body: &[u8]) -> Result<()> {
        let mut frame = Vec::with_capacity(8 + body.len());
        frame.extend(op.to_le_bytes());
        frame.extend((body.len() as u32).to_le_bytes());
        frame.extend(body);
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    async fn next(&mut self) -> Result<Value> {
        loop {
            let op = self.stream.read_u32_le().await?;
            let len = self.stream.read_u32_le().await? as usize;
            ensure!(len <= MAX_FRAME, "Invalid Discord message");
            let mut body = vec![0; len];
            self.stream.read_exact(&mut body).await?;
            match op {
                1 => return Ok(serde_json::from_slice(&body)?),
                2 => {
                    let reason: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let text = reason["message"].as_str().unwrap_or("no reason given");
                    // 4000: no such application.
                    if reason["code"] == 4000 {
                        return Err(NeedsUser(
                            "Discord does not know this Client ID. Check it and try again".into(),
                        )
                        .into());
                    }
                    bail!("Discord closed the connection: {text}");
                }
                3 => self.send(4, &body).await?,
                _ => {}
            }
        }
    }

    /// Sends a command and returns its `data`, or Discord's error code and message.
    async fn call(
        &mut self,
        cmd: &str,
        evt: Option<&str>,
        args: Value,
        wait: Duration,
    ) -> Result<Result<Value, (i64, String)>> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let mut body = json!({"cmd":cmd,"args":args,"nonce":nonce});
        if let Some(evt) = evt {
            body["evt"] = evt.into();
        }
        self.send(1, &serde_json::to_vec(&body)?).await?;
        timeout(wait, async {
            loop {
                let mut reply = self.next().await?;
                if reply["nonce"] != nonce.as_str() {
                    continue;
                }
                let data = reply["data"].take();
                return Ok(if reply["evt"] == "ERROR" {
                    Err((
                        data["code"].as_i64().unwrap_or_default(),
                        data["message"].as_str().unwrap_or_default().to_owned(),
                    ))
                } else {
                    Ok(data)
                });
            }
        })
        .await
        .context("Discord did not answer")?
    }
}

/// Explains a refused sign-in without repeating the secret.
fn refusal(reason: &str, secret: &str) -> String {
    let length = secret.chars().count();
    if reason != "invalid_client" {
        format!("Discord refused the sign-in. Check that the redirect is exactly {REDIRECT}")
    } else if length == SECRET_LENGTH {
        "Discord says the Client Secret is wrong. Copy it again, or reset it there".into()
    } else {
        format!(
            "The Client Secret is wrong: it has {length} characters instead of {SECRET_LENGTH}. Paste it with Ctrl+V"
        )
    }
}

/// Deafening also silences the user.
fn muted(settings: &Value) -> Option<bool> {
    let mute = settings["mute"].as_bool();
    let deaf = settings["deaf"].as_bool();
    mute.or(deaf)
        .map(|_| mute == Some(true) || deaf == Some(true))
}

#[cfg(unix)]
async fn connect(dirs: &[PathBuf]) -> Result<tokio::net::UnixStream> {
    for dir in dirs {
        for i in 0..10 {
            let path = dir.join(format!("discord-ipc-{i}"));
            if let Ok(stream) = tokio::net::UnixStream::connect(path).await {
                return Ok(stream);
            }
        }
    }
    bail!("Discord is not running")
}

fn socket_dirs() -> Vec<PathBuf> {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    ["", "app/com.discordapp.Discord", "snap.discord"]
        .iter()
        .map(|sub| base.join(sub))
        .collect()
}

/// Keeps `open` true only while the user is known to be muted on Discord.
pub struct Monitor<F> {
    path: PathBuf,
    open: watch::Sender<bool>,
    report: F,
    dirs: Vec<PathBuf>,
    token_url: String,
}

impl<F: Fn(Status)> Monitor<F> {
    pub fn new(path: PathBuf, open: watch::Sender<bool>, report: F) -> Self {
        Self {
            path,
            open,
            report,
            dirs: socket_dirs(),
            token_url: TOKEN_URL.into(),
        }
    }

    fn set(&self, status: Status) {
        // Close before anyone is told, and open last.
        self.open.send_replace(status == Status::Muted);
        (self.report)(status);
    }

    #[cfg(not(unix))]
    pub async fn run(self) {
        self.set(Status::Failed("Not available on this system".into()));
    }

    #[cfg(unix)]
    pub async fn run(self) {
        self.set(Status::Connecting);
        loop {
            let Err(error) = self.follow().await;
            if let Some(NeedsUser(text)) = error.downcast_ref() {
                return self.set(Status::Failed(text.clone()));
            }
            eprintln!("[DISCORD] {error:#}");
            self.set(Status::Waiting);
            tokio::time::sleep(RETRY).await;
        }
    }

    #[cfg(unix)]
    async fn follow(&self) -> Result<std::convert::Infallible> {
        let mut config = Config::load(&self.path).map_err(|e| NeedsUser(format!("{e:#}")))?;
        let mut rpc = Rpc {
            stream: connect(&self.dirs).await?,
            nonce: 0,
        };
        let hello = json!({"v":1,"client_id":config.client_id});
        rpc.send(0, &serde_json::to_vec(&hello)?).await?;
        timeout(REPLY, rpc.next())
            .await
            .context("Discord did not answer")??;
        self.sign_in(&mut rpc, &mut config).await?;

        // Subscribe first, so a change cannot fall between the two.
        for (cmd, evt) in [
            ("SUBSCRIBE", Some("VOICE_SETTINGS_UPDATE")),
            ("GET_VOICE_SETTINGS", None),
        ] {
            let data = rpc
                .call(cmd, evt, json!({}), REPLY)
                .await?
                .map_err(|(code, text)| anyhow::anyhow!("{cmd} failed ({code}): {text}"))?;
            if evt.is_none() {
                let muted = muted(&data).context("Discord did not report the mute state")?;
                self.set(if muted {
                    Status::Muted
                } else {
                    Status::Unmuted
                });
            }
        }
        loop {
            let event = rpc.next().await?;
            if event["evt"] == "VOICE_SETTINGS_UPDATE" {
                let muted = muted(&event["data"]).context("Discord sent an unknown mute state")?;
                if muted != *self.open.borrow() {
                    self.set(if muted {
                        Status::Muted
                    } else {
                        Status::Unmuted
                    });
                }
            }
        }
    }

    async fn sign_in<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        rpc: &mut Rpc<S>,
        config: &mut Config,
    ) -> Result<()> {
        if self.authenticate(rpc, config).await? {
            return Ok(());
        }
        if !config.refresh_token.is_empty() {
            let form = [
                ("grant_type", "refresh_token"),
                ("refresh_token", &config.refresh_token.clone()),
            ];
            if self.token(config, &form).await?.is_ok() && self.authenticate(rpc, config).await? {
                return Ok(());
            }
        }
        self.set(Status::Approve);
        let args = json!({"client_id":config.client_id,"scopes":SCOPES});
        let data = match rpc.call("AUTHORIZE", None, args, APPROVAL).await {
            Ok(Ok(data)) => data,
            Ok(Err((code, text))) => {
                return Err(NeedsUser(format!("Discord refused access ({code}): {text}")).into());
            }
            Err(e) => {
                return Err(NeedsUser(format!("Discord permission not given: {e:#}")).into());
            }
        };
        let code = data["code"].as_str().context("Discord sent no code")?;
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT),
        ];
        if let Err(reason) = self.token(config, &form).await? {
            return Err(NeedsUser(refusal(&reason, &config.client_secret)).into());
        }
        if !self.authenticate(rpc, config).await? {
            return Err(NeedsUser("Discord refused the new sign-in. Try again".into()).into());
        }
        Ok(())
    }

    async fn authenticate<S: AsyncRead + AsyncWrite + Unpin>(
        &self,
        rpc: &mut Rpc<S>,
        config: &Config,
    ) -> Result<bool> {
        if config.access_token.is_empty() {
            return Ok(false);
        }
        let args = json!({"access_token":config.access_token});
        Ok(rpc.call("AUTHENTICATE", None, args, REPLY).await?.is_ok())
    }

    /// Trades a code or refresh token for new tokens. The inner error is Discord's reason
    /// for refusing.
    async fn token(
        &self,
        config: &mut Config,
        form: &[(&str, &str)],
    ) -> Result<Result<(), String>> {
        let mut form = form.to_vec();
        let (id, secret) = (config.client_id.clone(), config.client_secret.clone());
        form.extend([("client_id", id.as_str()), ("client_secret", &secret)]);
        let response = reqwest::Client::builder()
            .user_agent("freefall")
            .timeout(REPLY)
            .build()?
            .post(&self.token_url)
            .form(&form)
            .send()
            .await
            .context("Reaching Discord")?;
        let status = response.status();
        if status == reqwest::StatusCode::BAD_REQUEST || status == reqwest::StatusCode::UNAUTHORIZED
        {
            let reply: Value = response.json().await.unwrap_or_default();
            return Ok(Err(reply["error"].as_str().unwrap_or_default().to_owned()));
        }
        ensure!(
            status.is_success(),
            "Discord sign-in failed (HTTP {status})"
        );
        let reply: Value = response.json().await?;
        let field = |name: &str| reply[name].as_str().map(str::to_owned);
        config.access_token = field("access_token").context("Discord sent no token")?;
        config.refresh_token = field("refresh_token").unwrap_or_default();
        // The bar may have switched the feature since this copy was read.
        config.enabled = Config::load(&self.path)?.enabled;
        config.save(&self.path)?;
        Ok(Ok(()))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use axum::{Router, routing::post};
    use std::os::unix::fs::PermissionsExt;
    use tokio::{net::UnixListener, sync::mpsc};

    type Server = Rpc<tokio::net::UnixStream>;

    async fn accept(listener: &UnixListener) -> Result<Server> {
        let mut stream = listener.accept().await?.0;
        ensure!(stream.read_u32_le().await? == 0, "expected a handshake");
        let len = stream.read_u32_le().await? as usize;
        let mut hello = vec![0; len];
        stream.read_exact(&mut hello).await?;
        ensure!(serde_json::from_slice::<Value>(&hello)?["v"] == 1);
        let mut server = Rpc { stream, nonce: 0 };
        event(&mut server, json!({"cmd":"DISPATCH","evt":"READY"})).await?;
        Ok(server)
    }

    async fn event(server: &mut Server, body: Value) -> Result<()> {
        server.send(1, &serde_json::to_vec(&body)?).await
    }

    async fn answer(
        server: &mut Server,
        cmd: &str,
        evt: Option<&str>,
        data: Value,
    ) -> Result<Value> {
        let request = server.next().await?;
        ensure!(request["cmd"] == cmd, "expected {cmd}, got {request}");
        let body = json!({"cmd":cmd,"evt":evt,"nonce":request["nonce"],"data":data});
        event(server, body).await?;
        Ok(request["args"].clone())
    }

    async fn voice(server: &mut Server, mute: bool) -> Result<()> {
        let data = json!({"mute":mute,"deaf":false});
        event(
            server,
            json!({"cmd":"DISPATCH","evt":"VOICE_SETTINGS_UPDATE","data":data}),
        )
        .await
    }

    #[tokio::test]
    async fn microphone_opens_only_while_muted() -> Result<()> {
        timeout(Duration::from_secs(20), async {
            let dir = tempfile::tempdir()?;
            let path = dir.path().join("discord.json");
            let mut config = Config {
                enabled: true,
                ..Config::default()
            };
            assert!(config.set_application("my app", "secret").is_err());
            config.set_application(" 123456789012345678 ", "secret")?;
            config.save(&path)?;
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);

            let http = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let token_url = format!("http://{}/token", http.local_addr()?);
            let (forms, mut form) = mpsc::unbounded_channel();
            let app = Router::new().route(
                "/token",
                post(move |body: String| async move {
                    forms.send(body).unwrap();
                    r#"{"access_token":"a1","refresh_token":"r1"}"#
                }),
            );
            tokio::spawn(async move { axum::serve(http, app).await });

            let listener = UnixListener::bind(dir.path().join("discord-ipc-0"))?;
            let (open, gate) = watch::channel(true);
            let (report, mut status) = mpsc::unbounded_channel();
            let monitor = Monitor {
                path: path.clone(),
                open,
                report: move |s| report.send(s).unwrap(),
                dirs: vec![dir.path().into()],
                token_url,
            };
            let task = tokio::spawn(monitor.run());
            let mut expect = async |expected: Status| {
                assert_eq!(status.recv().await, Some(expected.clone()));
                assert_eq!(*gate.borrow(), expected == Status::Muted);
            };
            expect(Status::Connecting).await;

            // First use: the user approves, and the code becomes a stored token.
            let mut discord = accept(&listener).await?;
            let args = answer(&mut discord, "AUTHORIZE", None, json!({"code":"c1"})).await?;
            assert_eq!(args["scopes"], json!(SCOPES));
            expect(Status::Approve).await;
            let args = answer(&mut discord, "AUTHENTICATE", None, json!({})).await?;
            assert_eq!(args["access_token"], "a1");
            assert!(form.recv().await.context("no request")?.contains("code=c1"));
            answer(&mut discord, "SUBSCRIBE", None, json!({})).await?;
            let deafened = json!({"mute":false,"deaf":true});
            answer(&mut discord, "GET_VOICE_SETTINGS", None, deafened).await?;
            expect(Status::Muted).await;
            voice(&mut discord, false).await?;
            expect(Status::Unmuted).await;
            voice(&mut discord, true).await?;
            expect(Status::Muted).await;

            // Discord quits while the microphone is open.
            drop(discord);
            expect(Status::Waiting).await;

            // It comes back with an expired token, which is renewed without asking again.
            let mut discord = accept(&listener).await?;
            let expired = json!({"code":4009,"message":"expired"});
            answer(&mut discord, "AUTHENTICATE", Some("ERROR"), expired).await?;
            answer(&mut discord, "AUTHENTICATE", None, json!({})).await?;
            assert!(
                form.recv()
                    .await
                    .context("no request")?
                    .contains("refresh_token=r1")
            );
            answer(&mut discord, "SUBSCRIBE", None, json!({})).await?;
            answer(
                &mut discord,
                "GET_VOICE_SETTINGS",
                None,
                json!({"mute":true}),
            )
            .await?;
            expect(Status::Muted).await;
            let saved = Config::load(&path)?;
            assert!(saved.enabled && saved.access_token == "a1");
            task.abort();
            Ok(())
        })
        .await?
    }

    #[test]
    fn refusals_say_what_to_fix_and_never_show_the_secret() {
        let secret = "s".repeat(31);
        let text = refusal("invalid_client", &secret);
        assert!(text.contains("31 characters") && !text.contains(&secret));
        assert!(!refusal("invalid_client", &"s".repeat(32)).contains("characters"));
        assert!(refusal("invalid_grant", &secret).contains(REDIRECT));
    }

    #[tokio::test]
    async fn gate_is_open_by_default_and_closes_without_an_owner() {
        assert!(Gate::default().open());
        let (tx, rx) = watch::channel(true);
        let mut gate = Gate::new(rx);
        assert!(gate.open());
        tx.send_replace(false);
        assert!(!gate.changed().await);
        tx.send_replace(true);
        assert!(gate.changed().await);
        drop(tx);
        assert!(!gate.changed().await);
    }
}
