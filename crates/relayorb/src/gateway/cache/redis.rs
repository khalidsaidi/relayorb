//! The few Redis commands that a shared cache needs, over one connection.

use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{bail, ensure, Context, Result};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream},
    net::TcpStream,
    sync::Mutex,
};

use super::{Key, MOST_NEAR};
use crate::gateway::db;

/// A cache that is slower than this is no help.
const PATIENCE: Duration = Duration::from_secs(2);
/// How long to go without Redis after it failed.
const PAUSE: Duration = Duration::from_secs(5);
/// More than any answer that is kept.
const MOST_BYTES: usize = 16 * 1024 * 1024;

trait Wire: AsyncRead + AsyncWrite + Send {}
impl<T: AsyncRead + AsyncWrite + Send> Wire for T {}
type Connection = BufStream<Pin<Box<dyn Wire>>>;

pub struct Redis {
    host: String,
    port: u16,
    tls: bool,
    /// What to say first: who we are, and which database to use.
    greeting: Vec<Vec<Vec<u8>>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    connection: Option<Connection>,
    /// Set after a failure.
    resting_until: Option<Instant>,
}

#[derive(Debug, PartialEq)]
enum Reply {
    Bytes(Vec<u8>),
    Nothing,
    List(Vec<Reply>),
}

impl Redis {
    pub fn new(address: &str) -> Result<Self> {
        // The parser's own message could repeat the password.
        let url = reqwest::Url::parse(address)
            .ok()
            .context("isn't a valid URL")?;
        ensure!(
            ["redis", "rediss"].contains(&url.scheme()),
            "has to start with redis:// or rediss://"
        );
        let host = url.host_str().context("has no host")?;
        let mut greeting = Vec::new();
        if let Some(password) = url.password() {
            let mut command = vec![b"AUTH".to_vec()];
            if !url.username().is_empty() {
                command.push(decoded(url.username()));
            }
            command.push(decoded(password));
            greeting.push(command);
        }
        let database = url.path().trim_matches('/');
        if !database.is_empty() {
            let _: u32 = database
                .parse()
                .ok()
                .context("has a database that isn't a number")?;
            greeting.push(vec![b"SELECT".to_vec(), database.into()]);
        }
        Ok(Self {
            host: host.trim_matches(['[', ']']).to_owned(),
            port: url.port().unwrap_or(6379),
            tls: url.scheme() == "rediss",
            greeting,
            state: Mutex::default(),
        })
    }

    pub async fn get(&self, key: &Key) -> Result<Option<Vec<u8>>> {
        let command = vec![b"GET".to_vec(), name("answer", key)];
        match self.run(vec![command]).await?.pop() {
            Some(Reply::Bytes(bytes)) => Ok(Some(bytes)),
            _ => Ok(None),
        }
    }

    pub async fn put(
        &self,
        key: &Key,
        entry: Vec<u8>,
        near: Option<(Key, Vec<u8>)>,
        ttl: Duration,
    ) -> Result<()> {
        let ttl = ttl.as_millis().max(1).to_string().into_bytes();
        let mut commands = vec![vec![
            b"SET".to_vec(),
            name("answer", key),
            entry,
            b"PX".to_vec(),
            ttl.clone(),
        ]];
        if let Some((bucket, vector)) = near {
            let list = name("near", &bucket);
            let item = [&key[..], &vector].concat();
            let most = format!("-{MOST_NEAR}").into_bytes();
            commands.push(vec![b"RPUSH".to_vec(), list.clone(), item]);
            commands.push(vec![b"LTRIM".to_vec(), list.clone(), most, b"-1".to_vec()]);
            commands.push(vec![b"PEXPIRE".to_vec(), list, ttl]);
        }
        self.run(commands).await.map(drop)
    }

    /// The earlier questions in a bucket, with the IDs of their answers.
    pub async fn near(&self, bucket: &Key) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let list = name("near", bucket);
        let command = vec![b"LRANGE".to_vec(), list, b"0".to_vec(), b"-1".to_vec()];
        let Some(Reply::List(items)) = self.run(vec![command]).await?.pop() else {
            return Ok(Vec::new());
        };
        let items = items.into_iter().filter_map(|item| match item {
            Reply::Bytes(mut id) if id.len() > 32 => {
                let vector = id.split_off(32);
                Some((id, vector))
            }
            _ => None,
        });
        Ok(items.collect())
    }

    async fn run(&self, commands: Vec<Vec<Vec<u8>>>) -> Result<Vec<Reply>> {
        let work = async {
            let mut state = self.state.lock().await;
            if state
                .resting_until
                .is_some_and(|until| until > Instant::now())
            {
                bail!("Redis failed a moment ago");
            }
            // A connection that sat idle can be gone. A new one gets a second chance.
            if let Some(mut open) = state.connection.take() {
                if let Ok(replies) = exchange(&mut open, &commands).await {
                    state.connection = Some(open);
                    return Ok(replies);
                }
            }
            let fresh = async {
                let mut open = self.connect().await?;
                let replies = exchange(&mut open, &commands).await?;
                anyhow::Ok((open, replies))
            };
            match fresh.await {
                Ok((open, replies)) => {
                    state.connection = Some(open);
                    state.resting_until = None;
                    Ok(replies)
                }
                Err(err) => {
                    state.resting_until = Some(Instant::now() + PAUSE);
                    Err(err)
                }
            }
        };
        match tokio::time::timeout(PATIENCE, work).await {
            Ok(result) => result,
            Err(_) => {
                self.state.lock().await.resting_until = Some(Instant::now() + PAUSE);
                bail!("Redis took too long to answer")
            }
        }
    }

    async fn connect(&self) -> Result<Connection> {
        let plain = TcpStream::connect((self.host.as_str(), self.port))
            .await
            .context("connect to Redis")?;
        plain.set_nodelay(true)?;
        let wire: Pin<Box<dyn Wire>> = if self.tls {
            let name = rustls::pki_types::ServerName::try_from(self.host.clone())?;
            let connector = tokio_rustls::TlsConnector::from(Arc::new(db::tls_config(
                std::env::var_os("RELAYORB_DB_CA").as_deref(),
            )?));
            let secure = connector.connect(name, plain).await;
            Box::pin(secure.context("connect to Redis over TLS")?)
        } else {
            Box::pin(plain)
        };
        let mut open = BufStream::new(wire);
        if !self.greeting.is_empty() {
            exchange(&mut open, &self.greeting).await?;
        }
        Ok(open)
    }
}

fn name(kind: &str, key: &Key) -> Vec<u8> {
    format!("relayorb:{kind}:{}", hex::encode(key)).into_bytes()
}

/// The text of a part of a URL.
fn decoded(part: &str) -> Vec<u8> {
    let bytes = part.as_bytes();
    let mut text = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let code = bytes
            .get(at + 1..at + 3)
            .filter(|_| bytes[at] == b'%')
            .and_then(|code| u8::from_str_radix(std::str::from_utf8(code).ok()?, 16).ok());
        text.push(code.unwrap_or(bytes[at]));
        at += if code.is_some() { 3 } else { 1 };
    }
    text
}

/// Sends commands together and reads the reply to each.
async fn exchange(open: &mut Connection, commands: &[Vec<Vec<u8>>]) -> Result<Vec<Reply>> {
    for command in commands {
        open.write_all(format!("*{}\r\n", command.len()).as_bytes())
            .await?;
        for part in command {
            open.write_all(format!("${}\r\n", part.len()).as_bytes())
                .await?;
            open.write_all(part).await?;
            open.write_all(b"\r\n").await?;
        }
    }
    open.flush().await?;
    let mut replies = Vec::new();
    for _ in commands {
        let reply = reply(open).await?;
        replies.push(reply);
    }
    Ok(replies)
}

async fn reply(open: &mut Connection) -> Result<Reply> {
    let (kind, rest) = line(open).await?;
    if kind != b'*' {
        return single(open, kind, rest).await;
    }
    let count: i64 = rest.parse()?;
    let mut items = Vec::new();
    for _ in 0..count.max(0) {
        let (kind, rest) = line(open).await?;
        items.push(single(open, kind, rest).await?);
    }
    Ok(Reply::List(items))
}

async fn line(open: &mut Connection) -> Result<(u8, String)> {
    let mut text = String::new();
    // No command here gets a long line back.
    let mut limited = (&mut *open).take(8_192);
    limited.read_line(&mut text).await?;
    ensure!(text.ends_with("\r\n"), "Redis hung up");
    let kind = text.as_bytes()[0];
    ensure!(kind.is_ascii(), "Redis sent something else than expected");
    Ok((kind, text[1..].trim_end().to_owned()))
}

async fn single(open: &mut Connection, kind: u8, rest: String) -> Result<Reply> {
    match kind {
        b'+' | b':' => Ok(Reply::Bytes(rest.into_bytes())),
        b'$' => {
            let Ok(length) = usize::try_from(rest.parse::<i64>()?) else {
                return Ok(Reply::Nothing);
            };
            ensure!(length <= MOST_BYTES, "Redis sent too much");
            let mut bytes = vec![0; length + 2];
            open.read_exact(&mut bytes).await?;
            bytes.truncate(length);
            Ok(Reply::Bytes(bytes))
        }
        b'-' => bail!("Redis refused a command: {rest}"),
        _ => bail!("Redis sent something else than expected"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_says_where_and_who() {
        let redis = Redis::new("rediss://me:p%40ss@cache.example.com:6380/2").unwrap();
        assert!(redis.tls);
        assert_eq!(
            (redis.host.as_str(), redis.port),
            ("cache.example.com", 6380)
        );
        assert_eq!(
            redis.greeting,
            [
                vec![b"AUTH".to_vec(), b"me".to_vec(), b"p@ss".to_vec()],
                vec![b"SELECT".to_vec(), b"2".to_vec()]
            ]
        );
        let redis = Redis::new("redis://:secret@localhost").unwrap();
        assert_eq!(redis.port, 6379);
        assert_eq!(redis.greeting[0], [b"AUTH".to_vec(), b"secret".to_vec()]);
        for wrong in ["http://x", "redis://", "redis://h/x"] {
            assert!(Redis::new(wrong).is_err(), "{wrong}");
        }
    }
}
