//! Alerts by email, over SMTP. Mail services such as Amazon SES, SendGrid, Resend, Gmail and
//! Microsoft 365 all speak it.

use std::{
    collections::{BTreeMap, BTreeSet},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use anyhow::{bail, ensure, Context, Result};
use axum::http::StatusCode;
use base64::{engine::general_purpose::STANDARD, Engine};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    net::TcpStream,
};

use super::{
    alerts::{Alert, Channel, Delivery},
    deliver::Reply,
    secret,
    settings::Email,
    Env,
};
use crate::gateway::{config::digest, db};

/// A server that checks for spam can take a while.
const PATIENCE: Duration = Duration::from_secs(45);
/// How long it may take to accept a message that it has. It may look for spam only then.
const VERDICT: Duration = Duration::from_secs(60);
/// The same once the message is delivered.
const GOODBYE: Duration = Duration::from_secs(2);
/// The most text of one reply.
const MOST: u64 = 16 * 1024;
/// The most people behind one budget who are told.
const MOST_OWNERS: usize = 50;

/// How to reach a mail server.
struct Server {
    host: String,
    port: u16,
    /// Whether an unencrypted connection is fine, as in one's own network.
    is_private: bool,
    login: Option<(String, String)>,
    tls: Arc<rustls::ClientConfig>,
}

/// One message, ready to go.
#[derive(Clone)]
pub struct Letter {
    server: Arc<Server>,
    from: String,
    to: Vec<String>,
    message: String,
}

/// How far one message got, over all attempts.
#[derive(Default)]
pub struct Progress {
    /// Addresses that need no further attempt.
    settled: BTreeSet<String>,
    /// Whether anyone has it.
    pub reached: bool,
    /// Whether the server fell silent when it had the whole message. It may have been delivered,
    /// so it isn't sent again.
    pub unsure: bool,
    /// Addresses that won't get it, each with the reason.
    pub refused: Vec<String>,
}

/// Whether this can stand in an envelope and a header as it is.
pub fn is_address(text: &str) -> bool {
    let plain = |byte: u8| byte.is_ascii_graphic() && !b"<>()[]\\,;:\"".contains(&byte);
    let parts = text.split_once('@');
    text.len() <= 254
        && text.bytes().all(plain)
        && parts
            .is_some_and(|(name, host)| !name.is_empty() && !host.is_empty() && !host.contains('@'))
}

/// Text in a header, which must not begin another one.
fn header(text: &str) -> String {
    if text
        .bytes()
        .all(|byte| byte == b' ' || byte.is_ascii_graphic())
        && text.len() < 900
        && !text.contains("=?")
    {
        return text.to_owned();
    }
    // Each word may have 75 characters.
    let mut words = vec![String::new()];
    for letter in text.chars() {
        let letter = if letter.is_control() { ' ' } else { letter };
        if words.last().map_or(0, String::len) + letter.len_utf8() > 42 {
            words.push(String::new());
        }
        words.last_mut().unwrap_or(&mut String::new()).push(letter);
    }
    let words = words
        .iter()
        .map(|word| format!("=?UTF-8?B?{}?=", STANDARD.encode(word)));
    words.collect::<Vec<_>>().join("\r\n ")
}

fn write(settings: &Email, alert: &Alert, to: &[String]) -> String {
    // Mail services drop a message whose ID they know. The same thing can happen again later.
    let id = hex::encode(&digest(&format!("{} {}", alert.id, alert.told_ms))[..12]);
    let host = settings.from.split_once('@').map_or("", |(_, host)| host);
    // The people behind a budget don't see who else is told.
    let mut owners = alert.owners().filter(|_| settings.owners);
    let shown = match (owners.next(), owners.next()) {
        (Some(owner), None) => owner.to_owned(),
        (Some(_), Some(_)) => "undisclosed-recipients:;".to_owned(),
        // A line may have 998 characters.
        (None, _) => to.join(",\r\n "),
    };
    let date = httpdate::fmt_http_date(std::time::SystemTime::now()).replace("GMT", "+0000");
    let link = alert.link.as_ref();
    let link = link.map_or_else(String::new, |link| format!("\n\nSee the dashboard: {link}"));
    let text = format!("{}.\n\n{}{link}\n", alert.title, alert.text);
    let text = STANDARD.encode(text.replace('\n', "\r\n"));
    let lines: Vec<&str> = text
        .as_bytes()
        .chunks(76)
        .filter_map(|line| std::str::from_utf8(line).ok())
        .collect();
    format!(
        "Date: {date}\r\nFrom: RelayOrb <{}>\r\nTo: {shown}\r\nSubject: {}\r\n\
         Message-ID: <relayorb.{id}@{host}>\r\nAuto-Submitted: auto-generated\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\
         Content-Transfer-Encoding: base64\r\n\r\n{}\r\n",
        settings.from,
        header(&alert.title),
        lines.join("\r\n")
    )
}

pub fn email(settings: &Email, env: Env) -> Result<Channel> {
    let login = match (&settings.username, &settings.password_env) {
        (Some(name), Some(variable)) => Some((name.clone(), secret(env, variable)?)),
        _ => None,
    };
    let (host, port, is_private) = settings.place()?;
    let server = Arc::new(Server {
        host,
        port,
        is_private,
        login,
        tls: Arc::new(db::tls_config(
            std::env::var_os("RELAYORB_SMTP_CA").as_deref(),
        )?),
    });
    let own = settings.clone();
    Ok(Channel {
        name: settings.audience().name("email"),
        render: Arc::new(move |alert: &Alert| {
            let mut to = own.to.clone();
            let owners = alert.owners().filter(|_| own.owners);
            // Mail servers take only so many at once. The leads come first.
            to.extend(owners.take(MOST_OWNERS).cloned());
            to.sort_unstable();
            to.dedup();
            Ok(Delivery::Mail(Letter {
                server: server.clone(),
                from: own.from.clone(),
                message: write(&own, alert, &to),
                to,
            }))
        }),
        advice: |status| match status {
            StatusCode::UNAUTHORIZED => {
                "Check the user name and the password. Many services want a password made for apps"
            }
            _ => "Check that this account may send from that address",
        },
        audience: settings.audience(),
    })
}

trait Wire: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Wire for T {}

struct Talk {
    wire: BufReader<Pin<Box<dyn Wire>>>,
}

/// What a server said, and whether it's worth trying again.
struct No {
    code: u16,
    said: String,
}

enum Trouble {
    Broken(anyhow::Error),
    No(No),
}

impl<E: Into<anyhow::Error>> From<E> for Trouble {
    fn from(err: E) -> Self {
        Self::Broken(err.into())
    }
}

impl Talk {
    async fn read(&mut self) -> Result<(u16, Vec<String>)> {
        let mut lines = Vec::new();
        let mut left = MOST;
        loop {
            let mut line = String::new();
            let read = (&mut self.wire).take(left).read_line(&mut line).await?;
            left = left.saturating_sub(read as u64);
            ensure!(line.ends_with('\n'), "it hung up");
            let line = line.trim_end();
            let code = line.get(..3).and_then(|code| code.parse().ok());
            let code: u16 = code.context("it doesn't speak SMTP")?;
            let is_last = line.as_bytes().get(3) != Some(&b'-');
            lines.push(line.get(4..).unwrap_or_default().to_owned());
            if is_last {
                return Ok((code, lines));
            }
        }
    }

    /// Sends a line and expects an answer that begins with one of these digits.
    async fn say(&mut self, line: &str, good: u16) -> Result<Vec<String>, Trouble> {
        self.wire
            .write_all(format!("{line}\r\n").as_bytes())
            .await?;
        self.wire.flush().await?;
        self.hear(good).await
    }

    async fn hear(&mut self, good: u16) -> Result<Vec<String>, Trouble> {
        let (code, lines) = self.read().await?;
        if code / 100 == good {
            return Ok(lines);
        }
        let said = lines.join(" ");
        Err(Trouble::No(No { code, said }))
    }
}

struct Delivered {
    talk: Talk,
    refused: Vec<(String, No)>,
}

impl Server {
    async fn secure(&self, plain: impl Wire + Unpin + 'static) -> Result<Pin<Box<dyn Wire>>> {
        let name = rustls::pki_types::ServerName::try_from(self.host.clone())?;
        let connector = tokio_rustls::TlsConnector::from(self.tls.clone());
        let secure = connector.connect(name, plain).await;
        Ok(Box::pin(secure.with_context(|| {
            format!("could not encrypt the connection to {}", self.host)
        })?))
    }

    /// Returns the addresses that were refused. If any is left, the server has the message for it,
    /// and its answer comes next.
    async fn deliver(&self, letter: &Letter, to: &[&String]) -> Result<Delivered, Trouble> {
        let plain = TcpStream::connect((self.host.as_str(), self.port)).await;
        let plain = plain.with_context(|| format!("could not connect to {}", self.host))?;
        let mut is_secure = self.port == 465;
        let wire: Pin<Box<dyn Wire>> = if is_secure {
            self.secure(plain).await?
        } else {
            Box::pin(plain)
        };
        let mut talk = Talk {
            wire: BufReader::new(wire),
        };
        talk.hear(2).await?;
        // The name of this machine is nobody's business.
        const HELLO: &str = "EHLO [127.0.0.1]";
        let mut offers = talk.say(HELLO, 2).await?;
        let has = |offers: &[String], name: &str| {
            offers
                .iter()
                .any(|line| line.trim().eq_ignore_ascii_case(name))
        };
        if !is_secure && has(&offers, "STARTTLS") {
            talk.say("STARTTLS", 2).await?;
            if !talk.wire.buffer().is_empty() {
                // Somebody in between put these in front of the encrypted part.
                Err(anyhow::anyhow!("{} spoke out of turn", self.host))?;
            }
            talk.wire = BufReader::new(self.secure(talk.wire.into_inner()).await?);
            is_secure = true;
            offers = talk.say(HELLO, 2).await?;
        }
        if !is_secure && !self.is_private {
            Err(anyhow::anyhow!("{} offers no encryption", self.host))?;
        }
        if let Some((name, password)) = &self.login {
            let ways: Vec<String> = offers
                .iter()
                .filter_map(|line| {
                    line.to_ascii_uppercase()
                        .strip_prefix("AUTH")
                        .map(str::to_owned)
                })
                .collect();
            let ways = ways.join(" ");
            let has = |way: &str| ways.split([' ', '=']).any(|known| known == way);
            if has("PLAIN") || !has("LOGIN") {
                let both = STANDARD.encode(format!("\0{name}\0{password}"));
                talk.say(&format!("AUTH PLAIN {both}"), 2).await?;
            } else {
                talk.say("AUTH LOGIN", 3).await?;
                talk.say(&STANDARD.encode(name), 3).await?;
                talk.say(&STANDARD.encode(password), 2).await?;
            }
        }
        talk.say(&format!("MAIL FROM:<{}>", letter.from), 2).await?;
        // One address that is gone must not keep the others from hearing.
        let mut refused = Vec::new();
        for to in to {
            match talk.say(&format!("RCPT TO:<{to}>"), 2).await {
                Ok(_) => {}
                Err(Trouble::No(no)) => refused.push(((*to).clone(), no)),
                Err(broken) => return Err(broken),
            }
        }
        if refused.len() < to.len() {
            talk.say("DATA", 3).await?;
            // The text is in base64, so no line can begin with a dot.
            let text = format!("{}.\r\n", letter.message);
            talk.wire.write_all(text.as_bytes()).await?;
            talk.wire.flush().await?;
        }
        Ok(Delivered { talk, refused })
    }
}

impl Letter {
    pub fn host(&self) -> &str {
        &self.server.host
    }

    /// What the server could repeat that isn't for everyone's eyes.
    pub fn secrets(&self) -> Vec<String> {
        let Some((name, password)) = &self.server.login else {
            return Vec::new();
        };
        vec![
            STANDARD.encode(format!("\0{name}\0{password}")),
            STANDARD.encode(password),
            password.clone(),
        ]
    }

    /// Sends it to those who aren't settled yet. Whoever has it doesn't get it again.
    pub async fn send(&self, progress: &mut Progress) -> Reply {
        let host = &self.server.host;
        let later = |why| Reply::Later {
            why,
            after: None,
            status: None,
        };
        let to: Vec<&String> = self
            .to
            .iter()
            .filter(|to| !progress.settled.contains(*to))
            .collect();
        let refusal = |No { code, said }| {
            let status = match code {
                530 | 534 | 535 | 538 => StatusCode::UNAUTHORIZED,
                _ => StatusCode::BAD_REQUEST,
            };
            let why = format!("{host} answered {code}");
            Reply::Refused { why, status, said }
        };
        match tokio::time::timeout(PATIENCE, self.server.deliver(self, &to)).await {
            Ok(Ok(Delivered { mut talk, refused })) => {
                if refused.len() < to.len() {
                    match tokio::time::timeout(VERDICT, talk.hear(2)).await {
                        Ok(Ok(_)) => {}
                        Ok(Err(Trouble::No(no))) if no.code / 100 == 4 => {
                            return later(format!("{host} answered {}", no.code));
                        }
                        Ok(Err(Trouble::No(no))) => return refusal(no),
                        Err(_) | Ok(Err(Trouble::Broken(_))) => progress.unsure = true,
                    }
                }
                // It's delivered, whatever comes of saying goodbye.
                let _ = tokio::time::timeout(GOODBYE, talk.say("QUIT", 2)).await;
                for to in to {
                    if refused.iter().all(|(address, _)| address != to) {
                        progress.reached = true;
                        progress.settled.insert(to.clone());
                    }
                }
                let mut put_off = Vec::new();
                let mut last = None;
                for (address, no) in refused {
                    if no.code / 100 == 4 {
                        put_off.push(format!("{address} with {}", no.code));
                    } else {
                        let code = no.code;
                        progress.refused.push(format!("{address} with {code}"));
                        progress.settled.insert(address);
                        last = Some(no);
                    }
                }
                match last {
                    _ if !put_off.is_empty() => {
                        later(format!("{host} put off {}", put_off.join(", ")))
                    }
                    Some(no) if !progress.reached => refusal(no),
                    _ => Reply::Accepted(0),
                }
            }
            Err(_) => later(format!("{host} didn't answer in time")),
            Ok(Err(Trouble::Broken(err))) => {
                let text = err.to_string();
                let is_whole = text.contains(host.as_str());
                later(if is_whole {
                    text
                } else {
                    format!("the connection to {host} broke: {text}")
                })
            }
            Ok(Err(Trouble::No(no))) if no.code / 100 == 4 => {
                later(format!("{host} answered {}", no.code))
            }
            Ok(Err(Trouble::No(no))) => refusal(no),
        }
    }
}

impl Email {
    /// The host and port, and whether they're in one's own network.
    pub fn place(&self) -> Result<(String, u16, bool)> {
        let url = reqwest::Url::parse(&format!("smtp://{}", self.server));
        let url = url.with_context(|| format!("{} isn't a mail server's name", self.server))?;
        let host = url.host_str().unwrap_or_default();
        let is_alone = url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && matches!(url.path(), "" | "/");
        ensure!(
            !host.is_empty() && is_alone,
            "logging.email.server is a name such as smtp.example.com, or with a port \
             smtp.example.com:465"
        );
        let is_private = crate::gateway::config::is_private(&url);
        let host = host.trim_matches(['[', ']']).to_owned();
        Ok((host, url.port().unwrap_or(587), is_private))
    }

    pub fn validate(&self) -> Result<()> {
        self.place()?;
        let all: BTreeMap<&str, &str> = std::iter::once(("from", self.from.as_str()))
            .chain(self.to.iter().map(|to| ("to", to.as_str())))
            .filter(|(_, address)| !is_address(address))
            .collect();
        if let Some((field, address)) = all.first_key_value() {
            bail!("logging.email.{field} has {address:?}, which isn't an address");
        }
        ensure!(
            (1..=50).contains(&self.to.len()),
            "logging.email.to needs 1 to 50 addresses"
        );
        ensure!(
            self.username.is_some() == self.password_env.is_some(),
            "logging.email needs both username and password_env, or neither"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_letter_that_may_have_arrived_is_not_sent_again() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let place = listener.local_addr().unwrap().to_string();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut wire = BufReader::new(stream);
            wire.write_all(b"220 hello\r\n").await.unwrap();
            let mut line = String::new();
            while line != ".\r\n" {
                line.clear();
                wire.read_line(&mut line).await.unwrap();
                let answer: &[u8] = match line.get(..4) {
                    Some("EHLO" | "MAIL" | "RCPT") => b"250 fine\r\n",
                    Some("DATA") => b"354 go on\r\n",
                    _ => b"",
                };
                wire.write_all(answer).await.unwrap();
            }
            // It hangs up without a word.
        });
        let settings = serde_json::json!({"server":place,"from":"a@b.c","to":"d@e.f"});
        let settings: Email = serde_json::from_value(settings).unwrap();
        let channel = email(&settings, &|_: &str| None).unwrap();
        let Delivery::Mail(letter) = (channel.render)(&Alert::sample()).unwrap() else {
            panic!("not a letter");
        };
        let mut progress = Progress::default();
        assert!(matches!(
            letter.send(&mut progress).await,
            Reply::Accepted(0)
        ));
        assert!(progress.reached && progress.unsure);
        server.await.unwrap();
    }

    #[test]
    fn a_name_cannot_begin_another_header() {
        assert_eq!(header("Key a has used 80%"), "Key a has used 80%");
        for text in ["x\r\nBcc: a@b.c", "Schlüssel für Zoë", "=?x?="] {
            let safe = header(text);
            assert!(safe.starts_with("=?UTF-8?B?"), "{safe}");
            let lines = safe.split("\r\n").skip(1);
            assert!(lines.into_iter().all(|line| line.starts_with(" =?")));
        }
        for bad in ["a", "@b", "a@", "a@b@c", "a b@c", "a@b>\r\nX", "é@b.c"] {
            assert!(!is_address(bad), "{bad}");
        }
        assert!(is_address("ann+alerts@example.com"));
    }

    #[test]
    fn a_server_has_a_port_or_the_usual_one() {
        let place = |server: &str| {
            let settings = serde_json::json!({"server":server,"from":"a@b.c","to":"d@e.f"});
            let settings: Email = serde_json::from_value(settings).unwrap();
            settings.place()
        };
        let is = |host: &str, port, private| (host.to_owned(), port, private);
        let found = place("smtp.example.com").unwrap();
        assert_eq!(found, is("smtp.example.com", 587, false));
        let found = place("smtp.example.com:465").unwrap();
        assert_eq!(found, is("smtp.example.com", 465, false));
        assert_eq!(place("mail:25").unwrap(), is("mail", 25, true));
        assert_eq!(place("[::1]:2525").unwrap(), is("::1", 2525, true));
        for bad in ["", "a b", "u:p@h", "h/x", "smtp://h"] {
            assert!(place(bad).is_err(), "{bad}");
        }
    }
}
