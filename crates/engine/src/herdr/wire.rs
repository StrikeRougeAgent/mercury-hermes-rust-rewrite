use super::{Core, VERSION};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::{
    io::{
        AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
        BufReader,
    },
    process::{Child, ChildStdin, ChildStdout},
    task::JoinHandle,
    time::timeout,
};
const LIMIT: usize = 16 * 1024 * 1024;
const START: Duration = Duration::from_secs(20);
const STDERR_LIMIT: usize = 4096;
const STDERR_WAIT: Duration = Duration::from_millis(500);

async fn write_frame(
    w: &mut (impl AsyncWrite + Unpin),
    channel: u32,
    kind: u8,
    data: &[u8],
) -> Result<()> {
    ensure!(data.len() <= LIMIT, "Herdr frame exceeds limit");
    let mut head = [0u8; 9];
    head[..4].copy_from_slice(&channel.to_le_bytes());
    head[4] = kind;
    head[5..].copy_from_slice(&(data.len() as u32).to_le_bytes());
    w.write_all(&head).await?;
    w.write_all(data).await?;
    w.flush().await?;
    Ok(())
}
async fn read_frame(r: &mut (impl AsyncRead + Unpin)) -> Result<(u32, u8, Vec<u8>)> {
    let ch = r.read_u32_le().await?;
    let kind = r.read_u8().await?;
    let len = r.read_u32_le().await? as usize;
    ensure!(len <= LIMIT, "Invalid Herdr frame length");
    let mut data = vec![0; len];
    r.read_exact(&mut data).await?;
    Ok((ch, kind, data))
}
async fn read_line(r: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    let mut data = Vec::new();
    r.take((LIMIT + 1) as u64)
        .read_until(b'\n', &mut data)
        .await?;
    ensure!(
        data.last() == Some(&b'\n') && data.len() <= LIMIT,
        "Incomplete or excessive Herdr response"
    );
    Ok(serde_json::from_slice(&data)?)
}
/// Core reports a refusal on stderr and exits without answering. Keep a bounded head of
/// it for the caller, and keep draining until EOF so a verbose Core never blocks on a
/// full pipe or gets EPIPE because the read end closed early.
async fn stderr_tail(mut stderr: impl AsyncRead + Unpin) -> String {
    let mut text = Vec::new();
    let mut chunk = [0u8; 512];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = STDERR_LIMIT - text.len();
                text.extend_from_slice(&chunk[..read.min(room)]);
            }
        }
    }
    String::from_utf8_lossy(&text).into_owned()
}

async fn stderr_reported(stderr: JoinHandle<String>) -> String {
    match timeout(STDERR_WAIT, stderr).await {
        Ok(Ok(text)) => text,
        _ => String::new(),
    }
}

fn core_failure(error: anyhow::Error, said: &str) -> anyhow::Error {
    let said = said.trim();
    if said.is_empty() {
        return error;
    }
    anyhow::anyhow!("{error:#}: Herdr Core reported: {said}")
}

pub struct Connection {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    framed: bool,
}
impl Connection {
    pub async fn open(core: &Core, framed: bool) -> Result<Self> {
        let mut child = core
            .command()?
            .arg("connect")
            .spawn()
            .context("Could not start pinned Herdr Core 0.1.22")?;
        let input = child.stdin.take().context("Herdr stdin unavailable")?;
        let output = BufReader::new(child.stdout.take().context("Herdr stdout unavailable")?);
        let stderr = tokio::spawn(stderr_tail(
            child.stderr.take().context("Herdr stderr unavailable")?,
        ));
        let mut this = Self {
            _child: child,
            input,
            output,
            framed: false,
        };
        let hello = match this
            .call("hello", json!({"generation":1,"framed":framed}))
            .await
        {
            Ok(hello) => hello,
            Err(error) => return Err(core_failure(error, &stderr_reported(stderr).await)),
        };
        ensure!(
            hello["generation"] == 1 && hello["version"] == VERSION,
            "Herdr Core must be {VERSION} (generation 1)"
        );
        this.framed = framed;
        Ok(this)
    }
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let mut bytes =
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))?;
        let reply = timeout(START, async {
            if self.framed {
                write_frame(&mut self.input, 0, 0, &bytes).await?;
                let (channel, kind, body) = read_frame(&mut self.output).await?;
                ensure!(channel == 0 && kind == 0, "Unexpected Herdr RPC frame");
                Ok(serde_json::from_slice(&body)?)
            } else {
                bytes.push(b'\n');
                self.input.write_all(&bytes).await?;
                self.input.flush().await?;
                read_line(&mut self.output).await
            }
        })
        .await
        .context("Herdr RPC timed out")??;
        ensure!(reply["id"] == 1, "Herdr returned an unexpected response");
        if let Some(error) = reply.get("error") {
            bail!(
                "Herdr {method}: {}",
                error["message"].as_str().unwrap_or("request failed")
            )
        }
        reply.get("result").cloned().context("Missing Herdr result")
    }
}

pub enum Frame {
    Bytes(Vec<u8>),
    Closed(Value),
}
pub struct Attach {
    connection: Connection,
    channel: u32,
}
impl Attach {
    pub(super) async fn open(core: &Core, name: &str, cols: u16, rows: u16) -> Result<Self> {
        let mut connection = Connection::open(core, true).await?;
        let result = connection
            .call(
                "terminal.attach",
                json!({"terminal":name,"history":1000,"cols":cols,"rows":rows}),
            )
            .await?;
        let channel = u32::try_from(
            result["channel"]
                .as_u64()
                .context("Missing Herdr channel")?,
        )?;
        ensure!(channel > 0, "Invalid Herdr channel");
        Ok(Self {
            connection,
            channel,
        })
    }
    /// Run the reader in its own task. Partial frames must survive competing viewer input.
    pub fn split(self) -> (Output, Input) {
        let Connection {
            _child,
            input,
            output,
            ..
        } = self.connection;
        (
            Output {
                _child,
                output,
                channel: self.channel,
            },
            Input {
                input,
                channel: self.channel,
            },
        )
    }
}
pub struct Output {
    _child: Child,
    output: BufReader<ChildStdout>,
    channel: u32,
}
pub struct Input {
    input: ChildStdin,
    channel: u32,
}
impl Output {
    pub async fn next(&mut self) -> Result<Frame> {
        loop {
            let (ch, kind, data) = read_frame(&mut self.output).await?;
            ensure!(ch == self.channel, "Unexpected terminal stream channel");
            match kind {
                0 => return Ok(Frame::Bytes(data)),
                1 => continue,
                2 => {
                    return Ok(Frame::Closed(if data.is_empty() {
                        Value::Null
                    } else {
                        serde_json::from_slice(&data)?
                    }));
                }
                _ => bail!("Unexpected Herdr stream frame"),
            }
        }
    }
}
impl Input {
    pub async fn send(&mut self, data: &[u8]) -> Result<()> {
        write_frame(&mut self.input, self.channel, 0, data).await
    }
    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<()> {
        let mut size = [0; 4];
        size[..2].copy_from_slice(&cols.to_le_bytes());
        size[2..].copy_from_slice(&rows.to_le_bytes());
        write_frame(&mut self.input, self.channel, 3, &size).await
    }
    pub async fn credit(&mut self, n: usize) -> Result<()> {
        write_frame(
            &mut self.input,
            self.channel,
            1,
            &u32::try_from(n)?.to_le_bytes(),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_core_refusal_text_is_kept_and_bounded() {
        assert_eq!(
            stderr_tail(&b"socket path too long\n"[..]).await,
            "socket path too long\n"
        );
        let long = vec![b'e'; 5000];
        let text = stderr_tail(&long[..]).await;
        assert_eq!(text.len(), 4096, "only a bounded head is kept");
        assert!(text.bytes().all(|byte| byte == b'e'));
    }

    #[tokio::test]
    async fn the_stderr_reader_keeps_draining_after_its_bounded_head() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let reader = tokio::spawn(stderr_tail(reader));
        let first = vec![b'a'; 5000];
        tokio::time::timeout(Duration::from_secs(5), writer.write_all(&first))
            .await
            .expect("the head reader must drain while the pipe stays open")
            .unwrap();
        tokio::task::yield_now().await;
        tokio::time::timeout(Duration::from_secs(5), writer.write_all(b"after the limit"))
            .await
            .expect("a later write must still reach a drained pipe")
            .unwrap();
        drop(writer);
        let text = tokio::time::timeout(Duration::from_secs(5), reader)
            .await
            .expect("the reader must finish at EOF")
            .unwrap();
        assert_eq!(text.len(), 4096, "only a bounded head is kept");
        assert!(text.bytes().all(|byte| byte == b'a'), "the head is the first bytes");
    }

    #[tokio::test]
    async fn a_reported_refusal_reaches_the_error_without_empty_noise() {
        let said = stderr_reported(tokio::spawn(async { "no socket here".to_owned() })).await;
        assert_eq!(said, "no socket here");
        let error = core_failure(
            anyhow::anyhow!("Incomplete or excessive Herdr response"),
            &said,
        );
        assert_eq!(
            error.to_string(),
            "Incomplete or excessive Herdr response: Herdr Core reported: no socket here"
        );
        let quiet = core_failure(anyhow::anyhow!("Incomplete or excessive Herdr response"), " \n");
        assert_eq!(quiet.to_string(), "Incomplete or excessive Herdr response");
    }
}
