//! One SSH session: connects, signs in, then feeds the server's output into a [`Screen`].
//! A files tab signs in the same way, but gets a [`Link`] to the server's files instead of a shell.
//! Questions such as passphrases are asked in the terminal itself, the way PuTTY does it.

use std::borrow::Cow;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use alacritty_terminal::event::{Event, EventListener};
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::sync::FairMutex;
use alacritty_terminal::term::{Config, Term, test::TermSize};
use alacritty_terminal::vte::ansi::Processor;
use russh::client::{self, AuthResult, KeyboardInteractiveAuthResponse};
use russh::keys::{
    Algorithm, HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate, known_hosts,
};
use russh::{Channel, ChannelMsg, MethodKind};
use tokio::net::TcpStream;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::{Mutex, Notify};
use zeroize::Zeroizing;

use crate::connections;
use crate::sftp::{self, Link};

/// How many times to ask for a password.
const ATTEMPTS: usize = 3;
/// How long a server gets to answer.
const PATIENCE: Duration = Duration::from_secs(15);
/// How many times to try getting a lost connection back, which takes about eight minutes.
const RETRIES: usize = 20;
/// How long to wait between timing round trips to the server.
const PING_EVERY: Duration = Duration::from_secs(5);
/// The latency before the first round trip is back.
pub const NOT_TIMED: u32 = u32::MAX;
/// The menu item that the warning about a changed fingerprint points to.
pub const FORGET: &str = "Forget fingerprint";

type Result<T, E = Box<dyn std::error::Error + Send + Sync>> = std::result::Result<T, E>;

pub enum Input {
    Data(Vec<u8>),
    Resize { columns: usize, lines: usize },
}

/// A server whose public key was just accepted.
pub struct Accepted {
    pub host: String,
    pub port: u16,
    pub key: String,
}

/// Where to connect and how, with everything inherited already worked out.
#[derive(Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    /// Asked for when it isn't set.
    pub username: Option<String>,
    pub sign_in: SignIn,
    /// The server's public key, if it has been accepted before.
    pub known_key: Option<String>,
}

#[derive(Clone)]
pub enum SignIn {
    Key(connections::Key),
    Password(Zeroizing<String>),
    Ask,
}

/// Shared with the window, so that reconnecting uses the latest settings.
pub type SharedTarget = Arc<std::sync::Mutex<Target>>;

/// Sends the terminal's own replies (such as cursor position reports) back to the server.
pub struct Replies(UnboundedSender<Input>);

impl EventListener for Replies {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(text) = event {
            let _ = self.0.send(Input::Data(text.into_bytes()));
        }
    }
}

/// The terminal contents, shared between the SSH task that writes it and the window that draws it.
pub struct Screen {
    pub term: FairMutex<Term<Replies>>,
    pub changed: Notify,
    /// Signed in, with a shell open or its files ready.
    pub connected: AtomicBool,
    /// The last round trip to the server, in milliseconds. If an answer is overdue, how late it is so far.
    pub latency: AtomicU32,
    /// For the window to save.
    pub accepted: std::sync::Mutex<Option<Accepted>>,
}

impl Screen {
    pub fn new(input: UnboundedSender<Input>) -> Self {
        let size = TermSize::new(80, 24);
        let term = FairMutex::new(Term::new(Config::default(), &size, Replies(input)));
        let latency = NOT_TIMED.into();
        Self { term, changed: Notify::new(), connected: false.into(), latency, accepted: Default::default() }
    }
}

struct Console {
    screen: Arc<Screen>,
    input: UnboundedReceiver<Input>,
    parser: Processor,
}

impl Console {
    fn write(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut *self.screen.term.lock(), bytes);
        self.screen.changed.notify_one();
    }

    /// Prints text that came from an unverified server. Control codes are dropped so it can't
    /// fake our own prompts or trigger a reply that lands in a password.
    fn write_untrusted(&mut self, text: &str) {
        let clean: String = text.chars().filter(|c| !c.is_control() || *c == '\n').collect();
        self.write(clean.replace('\n', "\r\n").as_bytes());
    }

    /// Something went wrong.
    fn write_problem(&mut self, text: &str) {
        self.write(b"\x1b[31m");
        self.write_untrusted(text);
        self.write(b"\x1b[0m\r\n");
    }

    /// Returns at Ctrl+C, ignoring anything else typed.
    async fn cancelled(&mut self) {
        while let Some(input) = self.input.recv().await {
            if matches!(input, Input::Data(bytes) if bytes.contains(&3)) {
                return;
            }
        }
    }

    /// Waits before trying again. Enter skips the wait, and Ctrl+C returns false.
    async fn wait_to_retry(&mut self, delay: Duration) -> bool {
        let done = tokio::time::sleep(delay);
        tokio::pin!(done);
        loop {
            tokio::select! {
                () = &mut done => return true,
                input = self.input.recv() => match input {
                    Some(Input::Data(bytes)) if bytes.contains(&3) => return false,
                    Some(Input::Data(bytes)) if bytes.contains(&b'\r') => return true,
                    Some(_) => {}
                    None => return false,
                }
            }
        }
    }

    async fn ask(&mut self, prompt: &str, echo: bool) -> Result<Zeroizing<String>> {
        self.write_untrusted(prompt);
        let mut line = Zeroizing::new(String::new());
        loop {
            let Some(input) = self.input.recv().await else { return Err("window closed".into()) };
            let Input::Data(bytes) = input else { continue };
            let bytes = Zeroizing::new(bytes);
            for c in String::from_utf8_lossy(&bytes).chars() {
                match c {
                    '\r' => {
                        self.write(b"\r\n");
                        return Ok(line);
                    }
                    '\x03' => return Err("Cancelled.".into()),
                    '\x7f' | '\x08' => {
                        if line.pop().is_some() && echo {
                            self.write(b"\x08 \x08");
                        }
                    }
                    c if c.is_control() => {}
                    c => {
                        line.push(c);
                        if echo {
                            self.write(c.to_string().as_bytes());
                        }
                    }
                }
            }
        }
    }
}

struct Verifier {
    console: Arc<Mutex<Console>>,
    screen: Arc<Screen>,
    host: String,
    port: u16,
    known_key: Option<String>,
    /// The server has shown its key, so any waiting from here on is for the user.
    answered: Arc<AtomicBool>,
}

impl Verifier {
    fn remember(&self, key: String) {
        *self.screen.accepted.lock().unwrap() = Some(Accepted { host: self.host.clone(), port: self.port, key });
        self.screen.changed.notify_one();
    }
}

impl client::Handler for Verifier {
    type Error = Box<dyn std::error::Error + Send + Sync>;

    async fn check_server_key(&mut self, key: &PublicKeyOrCertificate) -> Result<bool> {
        self.answered.store(true, Ordering::Relaxed);
        let PublicKeyOrCertificate::PublicKey { key, .. } = key else {
            return Err("This server uses a host certificate, which isn't supported yet.".into());
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256);
        let text = key.to_openssh()?;
        let changed = |expected: String, fix: String| {
            format!(
                "BLOCKED: this server's fingerprint has changed.\n\
                 It may have been reinstalled, or someone may be intercepting the connection.\n\
                 Expected: {expected}\nNow: {fingerprint}\n{fix}"
            )
        };
        if let Some(known) = &self.known_key {
            if *known == text {
                return Ok(true);
            }
            let expected = PublicKey::from_openssh(known).map(|key| key.fingerprint(HashAlg::Sha256).to_string());
            let fix = format!(
                "If you expected this, right-click the server in the list, choose \"{FORGET}\", then reconnect."
            );
            return Err(changed(expected.unwrap_or_default(), fix).into());
        }
        match known_hosts::check_known_hosts(&self.host, self.port, key) {
            Ok(true) => {
                self.remember(text);
                return Ok(true);
            }
            Err(russh::keys::Error::KeyChanged { line }) => {
                let expected = format!("line {line} of your .ssh\\known_hosts file");
                return Err(changed(expected, "If you expected this, remove that line, then reconnect.".into()).into());
            }
            // Not listed, or no readable list: ask.
            Ok(false) | Err(_) => {}
        }
        let mut console = self.console.lock().await;
        let prompt = format!(
            "First connection to {}:{}\n{} fingerprint: {fingerprint}\nType yes to trust and remember it: ",
            self.host,
            self.port,
            key.algorithm()
        );
        if console.ask(&prompt, true).await?.trim().eq_ignore_ascii_case("yes") {
            self.remember(text);
            Ok(true)
        } else {
            Err("Not trusted, so sign-in was never attempted.".into())
        }
    }

    async fn auth_banner(&mut self, banner: &str, _: &mut client::Session) -> Result<()> {
        self.console.lock().await.write_untrusted(banner);
        Ok(())
    }
}

/// How a session finished, when it wasn't an error that needs the user.
enum End {
    /// The shell exited.
    Closed,
    /// The connection dropped while the shell was open.
    Lost,
    /// There was no server to talk to, which may pass.
    Unreachable(String),
}

/// Runs until the window closes. Lost connections come back by themselves, and others when asked.
/// Given a `link`, it opens that instead of a shell.
pub async fn run(target: SharedTarget, screen: Arc<Screen>, input: UnboundedReceiver<Input>, link: Option<Arc<Link>>) {
    let console = Arc::new(Mutex::new(Console { screen: screen.clone(), input, parser: Processor::new() }));
    // While getting a lost connection back, how many times that has failed.
    let mut retry: Option<usize> = None;
    loop {
        let latest = target.lock().unwrap().clone();
        let started = Instant::now();
        let end = session(latest, &screen, &console, link.as_deref(), retry.is_some()).await;
        if let Some(link) = &link {
            *link.lock().unwrap() = None;
        }
        let mut console = console.lock().await;
        screen.connected.store(false, Ordering::Relaxed);
        let failures = match (&end, retry) {
            (Ok(End::Lost), None) => Some(0),
            // One that drops again straight away counts as another failure.
            (Ok(End::Lost), Some(_)) if started.elapsed() > PATIENCE => Some(0),
            (Ok(End::Lost | End::Unreachable(_)), Some(failures)) => Some(failures + 1),
            _ => None,
        };
        let was_retrying = retry.is_some();
        retry = failures.filter(|&failures| failures < RETRIES);
        if !(was_retrying && matches!(end, Ok(End::Unreachable(_))) && retry.is_some()) {
            // A dropped connection can leave a full-screen app's modes switched on.
            console.parser = Processor::new();
            console.write(b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1l\x1b[?2004l\x1b[?25h\x1b[0m\r\n");
            match end {
                Ok(End::Closed) => console.write(b"Disconnected.\r\n"),
                Ok(End::Lost) => console.write_problem("The connection was lost."),
                Ok(End::Unreachable(reason)) => console.write_problem(&reason),
                Err(e) => console.write_problem(&explain(&*e)),
            }
            if retry.is_some() {
                console.write(b"Reconnecting. Press Enter to try now, or Ctrl+C to stop.\r\n");
            }
        }
        if let Some(failures) = retry {
            let delay = [1, 2, 5, 10, 20].get(failures).copied().unwrap_or(30);
            if console.wait_to_retry(Duration::from_secs(delay)).await {
                continue;
            }
            retry = None;
        }
        while console.ask("Press Enter to reconnect.", false).await.is_err() {
            if console.input.is_closed() {
                return;
            }
        }
    }
}

/// Says what went wrong in terms of what to do about it.
fn explain(error: &(dyn std::error::Error + Send + Sync + 'static)) -> String {
    use russh::Error::*;
    match error.downcast_ref::<russh::Error>() {
        Some(NoCommonAlgo { kind, theirs, .. }) => format!(
            "This server only offers security settings this app doesn't support, probably because it's old.\n\
             {kind:?}: {}",
            theirs.join(", ")
        ),
        Some(Version) => "Something answered, but it isn't an SSH server. Check the port.".into(),
        Some(HUP | Disconnect | RecvError | SendError | IO(_)) => {
            "The server closed the connection before you were signed in.\n\
             It may be busy, blocking this PC after failed sign-ins, or not an SSH server at all."
                .into()
        }
        Some(ConnectionTimeout | KeepaliveTimeout | InactivityTimeout) => "The server stopped answering.".into(),
        Some(ChannelOpenFailure(_) | RequestDenied) => {
            "You're signed in, but the server refused to go any further.".into()
        }
        _ => error.to_string(),
    }
}

async fn reach(host: &str, port: u16) -> Result<TcpStream, String> {
    let connect = async {
        let addresses: Vec<_> = match tokio::net::lookup_host((host, port)).await {
            Ok(addresses) => addresses.collect(),
            Err(_) => return Err(format!("Can't find {host}. Check the address and your network connection.")),
        };
        TcpStream::connect(&addresses[..]).await.map_err(|e| match e.kind() {
            std::io::ErrorKind::ConnectionRefused => {
                format!("{host} is there, but nothing accepts connections on port {port}. Check the port, and that SSH is running.")
            }
            std::io::ErrorKind::TimedOut => no_answer(host, port),
            _ => format!("Couldn't reach {host}:{port}. {e}"),
        })
    };
    tokio::time::timeout(PATIENCE, connect).await.unwrap_or_else(|_| Err(no_answer(host, port)))
}

fn no_answer(host: &str, port: u16) -> String {
    format!("{host}:{port} didn't answer. It may be off, on another network or behind a firewall.")
}

/// Asks for the kind of key we know the server by, since many have several.
fn preferred_keys(known: &str) -> Vec<Algorithm> {
    let kind = known.split(' ').next().unwrap_or_default();
    let mut algorithms = russh::Preferred::DEFAULT.key.into_owned();
    algorithms.sort_by_key(|algorithm| match algorithm {
        Algorithm::Rsa { .. } => kind != "ssh-rsa",
        other => other.as_str() != kind,
    });
    algorithms
}

async fn session(
    target: Target,
    screen: &Arc<Screen>,
    console: &Arc<Mutex<Console>>,
    link: Option<&Link>,
    quiet: bool,
) -> Result<End> {
    let key = match &target.sign_in {
        SignIn::Key(key) => Some(unlock(key.clone()).await?),
        _ => None,
    };
    let username = match &target.username {
        Some(username) => username.clone(),
        None => console.lock().await.ask("Username: ", true).await?.trim().to_owned(),
    };
    let stream = {
        let mut console = console.lock().await;
        if !quiet {
            console.write_untrusted(&format!("Connecting to {}:{}\n", target.host, target.port));
        }
        tokio::select! {
            stream = reach(&target.host, target.port) => match stream {
                Ok(stream) => stream,
                Err(reason) => return Ok(End::Unreachable(reason)),
            },
            () = console.cancelled() => return Err("Cancelled.".into()),
        }
    };
    let mut config = client::Config::default();
    config.nodelay = true;
    // Notices a dead connection within about a minute.
    config.keepalive_interval = Some(Duration::from_secs(15));
    if let Some(known) = &target.known_key {
        config.preferred.key = Cow::Owned(preferred_keys(known));
    }
    let answered = Arc::new(AtomicBool::new(false));
    let verifier = Verifier {
        console: console.clone(),
        screen: screen.clone(),
        host: target.host.clone(),
        port: target.port,
        known_key: target.known_key.clone(),
        answered: answered.clone(),
    };
    let silence = async {
        tokio::time::sleep(PATIENCE).await;
        if answered.load(Ordering::Relaxed) {
            std::future::pending().await
        }
    };
    let mut session = tokio::select! {
        session = client::connect_stream(Arc::new(config), stream, verifier) => session?,
        () = silence => {
            let reason = "Something answered, but not the way an SSH server does. Check the port.";
            return Ok(End::Unreachable(reason.into()));
        }
    };
    sign_in(&mut session, &target, &username, key, console).await?;

    let channel = session.channel_open_session().await?;
    let mut console = console.lock().await;
    if let Some(link) = link {
        return share_files(&session, channel, screen, &mut console, link).await;
    }
    let (columns, lines) = {
        let term = console.screen.term.lock();
        (term.columns() as u32, term.screen_lines() as u32)
    };
    channel.request_pty(false, "xterm-256color", columns, lines, 0, 0, &[]).await?;
    channel.request_shell(true).await?;
    // Whatever was typed while there was no shell wasn't meant for this one.
    while console.input.try_recv().is_ok() {}
    console.write_untrusted(&format!("Connected to {} as {username}\n", target.host));
    screen.latency.store(NOT_TIMED, Ordering::Relaxed);
    screen.connected.store(true, Ordering::Relaxed);
    // Once the connection ends there may still be output to show, so the channel decides when it's over.
    let timing = async {
        time_round_trips(&session, screen).await;
        std::future::pending::<()>().await
    };
    tokio::pin!(timing);
    let mut exited = false;
    let (mut output, server) = channel.split();
    loop {
        // Programs can ask for a batch of changes to appear at once; show it anyway if they never finish.
        let batch_ends: Option<Instant> = console.parser.sync_timeout().sync_timeout();
        tokio::select! {
            message = output.wait() => match message {
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => console.write(&data),
                Some(ChannelMsg::Failure) => return Err("The server refused to open a shell.".into()),
                Some(ChannelMsg::Close) => return Ok(End::Closed),
                None => return Ok(if exited { End::Closed } else { End::Lost }),
                Some(ChannelMsg::ExitStatus { .. } | ChannelMsg::ExitSignal { .. }) => exited = true,
                Some(_) => {}
            },
            input = console.input.recv() => {
                let sent = match input {
                    Some(Input::Data(bytes)) => server.data_bytes(bytes).await,
                    Some(Input::Resize { columns, lines }) => {
                        server.window_change(columns as u32, lines as u32, 0, 0).await
                    }
                    None => return Ok(End::Closed),
                };
                if sent.is_err() {
                    return Ok(End::Lost);
                }
            },
            () = sleep_until(batch_ends) => {
                let Console { screen, parser, .. } = &mut *console;
                parser.stop_sync(&mut *screen.term.lock());
                screen.changed.notify_one();
            }
            () = &mut timing => {}
        }
    }
}

/// Lends out the server's files for as long as the connection lasts.
async fn share_files(
    session: &client::Handle<Verifier>,
    mut channel: Channel<client::Msg>,
    screen: &Screen,
    console: &mut Console,
    link: &Link,
) -> Result<End> {
    channel.request_subsystem(true, "sftp").await?;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::Failure | ChannelMsg::Close) => {
                return Err("You're signed in, but this server doesn't offer file transfers (SFTP).".into());
            }
            None => return Ok(End::Lost),
            Some(_) => {}
        }
    }
    *link.lock().unwrap() = Some(Arc::new(sftp::start(channel.into_stream()).await?));
    screen.latency.store(NOT_TIMED, Ordering::Relaxed);
    screen.connected.store(true, Ordering::Relaxed);
    screen.changed.notify_one();
    let window_closed = async { while console.input.recv().await.is_some() {} };
    tokio::select! {
        () = time_round_trips(session, screen) => Ok(End::Lost),
        () = window_closed => Ok(End::Closed),
    }
}

/// Runs alongside the session, until the connection ends.
async fn time_round_trips(session: &client::Handle<Verifier>, screen: &Screen) {
    let show = |started: Instant| {
        let now = started.elapsed().as_millis() as u32;
        if screen.latency.swap(now, Ordering::Relaxed) != now {
            screen.changed.notify_one();
        }
    };
    loop {
        let started = Instant::now();
        let answer = session.send_ping();
        tokio::pin!(answer);
        loop {
            tokio::select! {
                answer = &mut answer => match answer {
                    Ok(()) => break,
                    Err(_) => return,
                },
                () = tokio::time::sleep(Duration::from_secs(1)) => show(started),
            }
        }
        show(started);
        tokio::time::sleep(PING_EVERY).await;
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline.into()).await,
        None => std::future::pending().await,
    }
}

/// Unlocking is slow on purpose, so this keeps it off the threads that serve other sessions.
async fn unlock(key: connections::Key) -> Result<PrivateKey> {
    tokio::task::spawn_blocking(move || {
        russh::keys::decode_secret_key(&key.text, key.passphrase.as_ref().map(|p| p.as_str()))
            .map_err(|e| format!("Couldn't unlock the key {}: {e}", key.name).into())
    })
    .await?
}

async fn sign_in(
    session: &mut client::Handle<Verifier>,
    target: &Target,
    user: &str,
    mut key: Option<PrivateKey>,
    console: &Arc<Mutex<Console>>,
) -> Result<()> {
    let mut saved = match &target.sign_in {
        SignIn::Password(password) => Some(password.clone()),
        _ => None,
    };
    let had_key = key.is_some();
    let mut attempts = 0;
    let mut answers_wanted = true;
    let mut result = session.authenticate_none(user).await?;
    while let AuthResult::Failure { remaining_methods, .. } = result {
        let offers = |method| remaining_methods.contains(&method);
        if offers(MethodKind::PublicKey)
            && let Some(key) = key.take()
        {
            let hash = session.best_supported_rsa_hash().await?.flatten();
            let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
            result = session.authenticate_publickey(user, key).await?;
            if refused(&result) {
                console.lock().await.write_problem(&format!("The server didn't accept the key for {user}."));
            }
            continue;
        }
        if attempts == ATTEMPTS {
            return Err(format!("Sign-in failed. Check the username ({user}) and password.").into());
        }
        let had_password = saved.is_some();
        result = if answers_wanted && offers(MethodKind::KeyboardInteractive) {
            // Some servers offer this but refuse without asking anything; move on to a plain password then.
            let (result, asked) = answer_questions(session, user, &mut saved, console).await?;
            answers_wanted = asked;
            attempts += asked as usize;
            result
        } else if offers(MethodKind::Password) {
            let password = match saved.take() {
                Some(password) => password,
                None => {
                    attempts += 1;
                    let prompt = format!("{user}@{}'s password: ", target.host);
                    console.lock().await.ask(&prompt, false).await?
                }
            };
            session.authenticate_password(user, password.as_str()).await?
        } else if had_key {
            let advice = "Copy the public key from Settings into the server's authorized_keys file.";
            return Err(format!("Sign-in failed. The server only accepts keys it knows for {user}.\n{advice}").into());
        } else {
            return Err(
                "Sign-in failed. The server doesn't accept passwords, so choose a key for this connection.".into()
            );
        };
        if had_password && saved.is_none() && refused(&result) {
            console.lock().await.write_problem("The server didn't accept the saved password.");
        }
    }
    Ok(())
}

/// False if the server accepted this step but wants another one as well.
fn refused(result: &AuthResult) -> bool {
    matches!(result, AuthResult::Failure { partial_success: false, .. })
}

/// Most servers use this to ask for a password, and some for a one-time code as well.
/// Also returns whether the server asked anything.
async fn answer_questions(
    session: &mut client::Handle<Verifier>,
    user: &str,
    saved: &mut Option<Zeroizing<String>>,
    console: &Arc<Mutex<Console>>,
) -> Result<(AuthResult, bool)> {
    let mut asked = false;
    let mut response = session.authenticate_keyboard_interactive_start(user, None).await?;
    loop {
        match response {
            KeyboardInteractiveAuthResponse::Success => return Ok((AuthResult::Success, asked)),
            KeyboardInteractiveAuthResponse::Failure { remaining_methods, partial_success } => {
                return Ok((AuthResult::Failure { remaining_methods, partial_success }, asked));
            }
            KeyboardInteractiveAuthResponse::InfoRequest { instructions, prompts, .. } => {
                let mut answers = Vec::new();
                {
                    let mut console = console.lock().await;
                    if !instructions.is_empty() {
                        console.write_untrusted(&format!("{instructions}\n"));
                    }
                    asked |= !prompts.is_empty();
                    for question in prompts {
                        // The saved password must not end up in, say, a request for a one-time code.
                        let wants_password = !question.echo && question.prompt.to_lowercase().contains("password");
                        if wants_password && let Some(password) = saved.take() {
                            answers.push(password.to_string());
                            continue;
                        }
                        answers.push(console.ask(&question.prompt, question.echo).await?.to_string());
                    }
                }
                response = session.authenticate_keyboard_interactive_respond(answers).await?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::index::{Column, Line, Point};
    use russh::keys::decode_secret_key;
    use russh::server::{self, Auth, Msg, Server as _, Session};
    use russh::{Channel, ChannelId, MethodSet, Pty};
    use tokio::sync::mpsc::unbounded_channel;

    /// Accepts "letmein", greets with the terminal size, and hangs up on "bye".
    #[derive(Clone, Default)]
    struct TestServer {
        size: (u32, u32),
    }

    impl server::Server for TestServer {
        type Handler = Self;
        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self {
            self.clone()
        }
    }

    impl server::Handler for TestServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, russh::Error> {
            let proceed_with_methods =
                Some(MethodSet::from(&[MethodKind::Password, MethodKind::KeyboardInteractive][..]));
            Ok(if password == "letmein" {
                Auth::Accept
            } else {
                Auth::Reject { proceed_with_methods, partial_success: false }
            })
        }

        async fn channel_open_session(
            &mut self,
            _: Channel<Msg>,
            reply: server::ChannelOpenHandle,
            _: &mut Session,
        ) -> Result<(), russh::Error> {
            reply.accept().await;
            Ok(())
        }

        async fn pty_request(
            &mut self,
            _: ChannelId,
            _: &str,
            columns: u32,
            lines: u32,
            _: u32,
            _: u32,
            _: &[(Pty, u32)],
            _: &mut Session,
        ) -> Result<(), russh::Error> {
            self.size = (columns, lines);
            Ok(())
        }

        async fn shell_request(&mut self, id: ChannelId, session: &mut Session) -> Result<(), russh::Error> {
            session.channel_success(id)?;
            session.data(id, format!("welcome {:?}\r\n", self.size).into_bytes())
        }

        async fn window_change_request(
            &mut self,
            id: ChannelId,
            columns: u32,
            lines: u32,
            _: u32,
            _: u32,
            session: &mut Session,
        ) -> Result<(), russh::Error> {
            session.data(id, format!("resized {:?}\r\n", (columns, lines)).into_bytes())
        }

        async fn data(&mut self, id: ChannelId, data: &[u8], session: &mut Session) -> Result<(), russh::Error> {
            match data {
                b"bye" => session.close(id),
                b"drop" => Err(russh::Error::Disconnect),
                _ => session.data(id, data.to_vec()),
            }
        }
    }

    async fn wait_for(screen: &Screen, expected: &str) {
        wait_for_times(screen, expected, 1).await;
    }

    async fn wait_for_times(screen: &Screen, expected: &str, times: usize) {
        let mut shown = String::new();
        for _ in 0..1000 {
            {
                let term = screen.term.lock();
                let end = Point::new(Line(term.screen_lines() as i32 - 1), Column(term.columns() - 1));
                shown = term.bounds_to_string(Point::new(Line(0), Column(0)), end);
            }
            if shown.matches(expected).count() >= times {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("never saw {expected:?}, only:\n{shown}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn full_session() {
        let mut config = server::Config::default();
        let host_key = include_str!("../tests/keys/ed25519-v3-open.ppk");
        config.keys = vec![decode_secret_key(host_key, None).unwrap()];
        config.auth_rejection_time = Duration::ZERO;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { TestServer::default().run_on_socket(Arc::new(config), &listener).await });

        let (sender, receiver) = unbounded_channel();
        let screen = Arc::new(Screen::new(sender.clone()));
        let username = Some("sam".into());
        let target = Target { host: "127.0.0.1".into(), port, username, sign_in: SignIn::Ask, known_key: None };
        let target = Arc::new(std::sync::Mutex::new(target));
        let task = tokio::spawn(run(target.clone(), screen.clone(), receiver, None));
        let send = |text: &str| sender.send(Input::Data(text.into())).unwrap();

        // Refusing an unknown server must stop before any password is asked for.
        wait_for(&screen, "Type yes to trust and remember it:").await;
        send("no\r");
        wait_for(&screen, "sign-in was never attempted").await;
        send("\r");
        wait_for_times(&screen, "Type yes to trust and remember it:", 2).await;
        assert!(screen.accepted.lock().unwrap().is_none());
        send("yes\r");
        wait_for(&screen, "sam@127.0.0.1's password:").await;
        let accepted = screen.accepted.lock().unwrap().take().unwrap();
        assert_eq!((accepted.host.as_str(), accepted.port), ("127.0.0.1", port));
        send("wrong\r");
        send("letmeinn\x7f\r");
        wait_for(&screen, "welcome (80, 24)").await;
        assert!(screen.connected.load(Ordering::Relaxed));

        send("hello there");
        wait_for(&screen, "hello there").await;
        for _ in 0..100 {
            if screen.latency.load(Ordering::Relaxed) != NOT_TIMED {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(screen.latency.load(Ordering::Relaxed) < 1000);
        sender.send(Input::Resize { columns: 100, lines: 30 }).unwrap();
        wait_for(&screen, "resized (100, 30)").await;
        send("bye");
        wait_for(&screen, "Disconnected.").await;
        assert!(!screen.connected.load(Ordering::Relaxed));

        // Reconnecting uses settings changed since: now the password is saved and the username isn't.
        {
            let mut target = target.lock().unwrap();
            target.username = None;
            target.sign_in = SignIn::Password(Zeroizing::new("letmein".into()));
            target.known_key = Some(accepted.key);
        }
        send("\r");
        wait_for(&screen, "Username:").await;
        send("alex\r");
        wait_for(&screen, "Connected to 127.0.0.1 as alex").await;
        send("still here");
        wait_for(&screen, "still here").await;

        // A lost connection comes back by itself, without what was typed in between.
        target.lock().unwrap().username = Some("robin".into());
        send("drop");
        wait_for(&screen, "The connection was lost.").await;
        send("typed too late");
        wait_for(&screen, "Connected to 127.0.0.1 as robin").await;
        send("back again");
        wait_for(&screen, "back again").await;

        let shown = {
            let term = screen.term.lock();
            term.bounds_to_string(Point::new(term.topmost_line(), Column(0)), Point::new(Line(23), Column(79)))
        };
        assert!(!shown.contains("typed too late"));
        assert!(!shown.contains("letmein") && !shown.contains("wrong"), "a password was shown:\n{shown}");
        drop(sender);
        task.abort();
    }

    /// Connects once and returns the terminal's text when it stops to wait for Enter.
    async fn outcome(target: Target) -> String {
        let (sender, receiver) = unbounded_channel();
        let screen = Arc::new(Screen::new(sender));
        screen.term.lock().resize(TermSize::new(200, 24));
        let task = tokio::spawn(run(Arc::new(std::sync::Mutex::new(target)), screen.clone(), receiver, None));
        wait_for(&screen, "Press Enter to reconnect.").await;
        task.abort();
        let term = screen.term.lock();
        term.bounds_to_string(Point::new(Line(0), Column(0)), Point::new(Line(23), Column(199)))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn problems_are_explained() {
        let target = |port, known_key: Option<&str>| Target {
            host: "127.0.0.1".into(),
            port,
            username: Some("sam".into()),
            sign_in: SignIn::Password(Zeroizing::new("letmein".into())),
            known_key: known_key.map(String::from),
        };
        let listen = || async { tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap() };

        // A changed fingerprint stops before the saved password is sent.
        let mut config = server::Config::default();
        config.keys = vec![decode_secret_key(include_str!("../tests/keys/ed25519-v3-open.ppk"), None).unwrap()];
        let ssh = listen().await;
        let port = ssh.local_addr().unwrap().port();
        tokio::spawn(async move { TestServer::default().run_on_socket(Arc::new(config), &ssh).await });
        let other = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
        let shown = outcome(target(port, Some(other))).await;
        assert!(shown.contains("BLOCKED") && shown.contains(FORGET) && !shown.contains("Connected"), "{shown}");

        let closed = listen().await.local_addr().unwrap().port();
        let shown = outcome(target(closed, None)).await;
        assert!(shown.contains("nothing accepts connections on port"), "{shown}");

        let web = listen().await;
        let port = web.local_addr().unwrap().port();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let (mut stream, _) = web.accept().await.unwrap();
            stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await.unwrap();
        });
        let shown = outcome(target(port, None)).await;
        assert!(shown.contains("not an SSH server at all"), "{shown}");

        let missing = Target { host: "no-such-server.invalid".into(), ..target(22, None) };
        let shown = outcome(missing).await;
        assert!(shown.contains("Can't find no-such-server.invalid"), "{shown}");
    }

    #[test]
    fn asks_for_the_kind_of_key_it_knows() {
        assert_eq!(preferred_keys("ssh-rsa AAAA")[0].as_str(), "rsa-sha2-512");
        assert_eq!(preferred_keys("ecdsa-sha2-nistp384 AAAA")[0].as_str(), "ecdsa-sha2-nistp384");
        assert_eq!(preferred_keys("ssh-rsa AAAA").len(), russh::Preferred::DEFAULT.key.len());
    }
}
