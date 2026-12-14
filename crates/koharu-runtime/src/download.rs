//! File downloads and progress events.

use std::{
    future::Future,
    path::Path,
    sync::{
        Arc, LazyLock, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use backon::{BackoffBuilder as _, ExponentialBuilder, Retryable};
use futures::{StreamExt, TryStreamExt, stream};
use reqwest::{StatusCode, header};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncSeekExt, AsyncWriteExt, BufWriter},
    sync::broadcast,
};

use crate::network;

const EVENT_CAPACITY: usize = 256;
const CHUNK_SIZE: u64 = 64 * 1024 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(50);
const RETRY_MAX_DELAY: Duration = Duration::from_secs(5);
const RETRY_MIN_DELAY: Duration = Duration::from_millis(250);
const WRITE_BUFFER_SIZE: usize = 256 * 1024;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static EVENTS: LazyLock<broadcast::Sender<Event>> =
    LazyLock::new(|| broadcast::channel(EVENT_CAPACITY).0);
type DownloadClient = Arc<reqwest_middleware::ClientWithMiddleware>;

static CLIENT: OnceLock<DownloadClient> = OnceLock::new();

struct Activity {
    id: u64,
    name: String,
}

#[derive(Clone, Copy)]
struct Chunk {
    start: u64,
    end: u64,
}

impl Chunk {
    const fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

impl Activity {
    fn start(name: String) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let _ = EVENTS.send(Event::Started {
            id,
            name: name.clone(),
        });
        Self { id, name }
    }

    fn progress(&self, completed: u64, total: u64) {
        let _ = EVENTS.send(Event::Progress {
            id: self.id,
            name: self.name.clone(),
            completed,
            total,
        });
    }

    async fn finish(self, destination: &Path, result: Result<()>) -> Result<()> {
        match result {
            Ok(()) => {
                let _ = EVENTS.send(Event::Finished { id: self.id });
                Ok(())
            }
            Err(error) => {
                let _ = tokio::fs::remove_file(destination).await;
                let _ = EVENTS.send(Event::Failed {
                    id: self.id,
                    name: self.name,
                    error: error.to_string(),
                });
                Err(error)
            }
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Event {
    Started {
        id: u64,
        name: String,
    },
    Progress {
        id: u64,
        name: String,
        completed: u64,
        total: u64,
    },
    Finished {
        id: u64,
    },
    Failed {
        id: u64,
        name: String,
        error: String,
    },
}

#[must_use]
pub fn subscribe() -> broadcast::Receiver<Event> {
    EVENTS.subscribe()
}

fn client(http: reqwest::Client, max_retries: usize) -> DownloadClient {
    CLIENT
        .get_or_init(|| {
            Arc::new(
                reqwest_middleware::ClientBuilder::new(http)
                    .with(reqwest_retry::RetryTransientMiddleware::new_with_policy(
                        reqwest_retry::policies::ExponentialBackoff::builder()
                            .build_with_max_retries(max_retries as u32),
                    ))
                    .build(),
            )
        })
        .clone()
}

#[tracing::instrument(skip_all, fields(destination = %destination.display()))]
pub(crate) async fn fetch(url: &str, destination: &Path) -> Result<()> {
    let name = reqwest::Url::parse(url)
        .ok()
        .and_then(|url| {
            url.path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "download".to_owned());
    let config = network::config()?;
    let http = network::http()?;
    let read_timeout = Duration::from_secs(config.read_timeout.max(1));
    let max_retries = config.max_retries as usize;
    let client = client(http, max_retries);
    let activity = Activity::start(name.to_owned());
    let result = fetch_http(
        &activity,
        &client,
        url,
        destination,
        read_timeout,
        max_retries,
    )
    .await;
    activity.finish(destination, result).await
}

/// Receives a named artifact from `source` into `destination`.
///
/// `source(start, total)` returns the bytes from byte `start` through `total`,
/// and `None` for a total nobody has disclosed yet. `retryable` decides which
/// failures get another attempt: the source owns that judgement because it
/// knows whether an error was a transport fault or a missing file.
///
/// A failed attempt keeps the bytes it wrote at `destination`, and the next
/// attempt asks the source for the rest. Restarting a stalled transfer of a few
/// hundred megabytes from byte zero discards everything the connection had
/// already delivered and reaches the same stall again, so a source that reports
/// its total is resumed instead.
#[tracing::instrument(skip_all, fields(destination = %destination.display()))]
pub(crate) async fn receive<F, S, B, E, Source, Retryable>(
    name: &str,
    destination: &Path,
    source: Source,
    retryable: Retryable,
) -> Result<()>
where
    F: Future<Output = Result<(Option<u64>, S)>>,
    S: futures::Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
    Source: Fn(u64, Option<u64>) -> F,
    Retryable: Fn(&anyhow::Error) -> bool,
{
    let config = network::config()?;
    let read_timeout = Duration::from_secs(config.read_timeout.max(1));
    let activity = Activity::start(name.to_owned());
    let result = receive_resumable(
        &activity,
        destination,
        source,
        retryable,
        read_timeout,
        config.max_retries as usize,
    )
    .await;
    activity.finish(destination, result).await
}

async fn receive_resumable<F, S, B, E, Source, Retryable>(
    activity: &Activity,
    destination: &Path,
    source: Source,
    retryable: Retryable,
    read_timeout: Duration,
    max_retries: usize,
) -> Result<()>
where
    F: Future<Output = Result<(Option<u64>, S)>>,
    S: futures::Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
    Source: Fn(u64, Option<u64>) -> F,
    Retryable: Fn(&anyhow::Error) -> bool,
{
    let mut backoff = backoff(max_retries).build();
    let mut start = 0_u64;
    let mut total: Option<u64> = None;
    let mut attempt = 0_usize;
    loop {
        attempt += 1;
        let result = match source(start, total).await {
            Ok((remaining, stream)) => {
                let remaining = match (remaining, total) {
                    (Some(remaining), Some(total)) => {
                        let announced = start + remaining;
                        ensure!(
                            announced == total,
                            "download length changed from {total} to {announced} bytes after byte {start}"
                        );
                        Some(remaining)
                    }
                    (Some(remaining), None) => {
                        total = Some(start + remaining);
                        Some(remaining)
                    }
                    (None, _) => {
                        ensure!(
                            start == 0,
                            "download source did not report the remaining length after byte {start}"
                        );
                        None
                    }
                };
                write_stream(
                    activity,
                    destination,
                    start,
                    remaining,
                    read_timeout,
                    stream,
                )
                .await
            }
            Err(error) => Err(error),
        };
        let error = match result {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };
        if !retryable(&error) {
            return Err(error);
        }
        let Some(delay) = backoff.next() else {
            return Err(error);
        };
        start = installed_len(destination).await;
        if total.is_some_and(|total| start >= total) {
            // Every announced byte is on disk; only the last flush failed.
            return Ok(());
        }
        tracing::warn!(
            attempt,
            start,
            total = total.unwrap_or_default(),
            ?delay,
            %error,
            "retrying download from the bytes already received"
        );
        tokio::time::sleep(delay).await;
    }
}

/// The bytes an interrupted attempt left at `destination`.
async fn installed_len(destination: &Path) -> u64 {
    tokio::fs::metadata(destination)
        .await
        .map(|metadata| metadata.len())
        .unwrap_or(0)
}

async fn fetch_http(
    activity: &Activity,
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &str,
    destination: &Path,
    read_timeout: Duration,
    max_retries: usize,
) -> Result<()> {
    let probe = || async {
        tokio::time::timeout(
            read_timeout,
            client
                .get(url)
                .header(header::RANGE, "bytes=0-0")
                .header(header::ACCEPT_ENCODING, "identity")
                .send(),
        )
        .await
        .context("download probe timed out")?
        .map_err(anyhow::Error::from)
    };
    let response = probe
        .retry(backoff(max_retries))
        .when(retryable)
        .notify(|error, delay| tracing::warn!(?delay, %error, "retrying download probe"))
        .await?;
    if response.status() == StatusCode::PARTIAL_CONTENT {
        let content_range = response
            .headers()
            .get(header::CONTENT_RANGE)
            .context("range probe omitted Content-Range")?
            .to_str()?;
        let (_, total) = content_range
            .split_once('/')
            .context("range probe returned invalid Content-Range")?;
        let total = total.parse::<u64>()?;
        if total == 0 {
            tokio::fs::File::create(destination).await?;
            return Ok(());
        }
        return fetch_ranges(
            activity,
            client,
            url,
            destination,
            total,
            read_timeout,
            max_retries,
        )
        .await;
    }
    if response.status() == StatusCode::RANGE_NOT_SATISFIABLE
        && response
            .headers()
            .get(header::CONTENT_RANGE)
            .is_some_and(|value| value == "bytes */0")
    {
        tokio::fs::File::create(destination).await?;
        return Ok(());
    }
    let response = response.error_for_status()?;
    drop(response);
    (|| fetch_stream(activity, client, url, destination, read_timeout))
        .retry(backoff(max_retries))
        .when(retryable)
        .notify(|error, delay| tracing::warn!(?delay, %error, "retrying download stream"))
        .await
}

async fn fetch_stream(
    activity: &Activity,
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &str,
    destination: &Path,
    read_timeout: Duration,
) -> Result<()> {
    let response = tokio::time::timeout(
        read_timeout,
        client
            .get(url)
            .header(header::ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await
    .context("download request timed out")??
    .error_for_status()?;
    write_stream(
        activity,
        destination,
        0,
        response.content_length(),
        read_timeout,
        response.bytes_stream(),
    )
    .await
}

async fn fetch_ranges(
    activity: &Activity,
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &str,
    destination: &Path,
    total: u64,
    read_timeout: Duration,
    max_retries: usize,
) -> Result<()> {
    tokio::fs::File::create(destination)
        .await?
        .set_len(total)
        .await?;
    let completed = Arc::new(AtomicU64::new(0));
    let chunks = (0..total).step_by(CHUNK_SIZE as usize).map(|start| Chunk {
        start,
        end: (start + CHUNK_SIZE).min(total) - 1,
    });
    stream::iter(chunks)
        .map(|chunk| {
            let completed = Arc::clone(&completed);
            async move {
                (|| fetch_range(client, url, destination, total, chunk, read_timeout))
                    .retry(backoff(max_retries))
                    .when(retryable)
                    .notify(|error, delay| {
                        tracing::warn!(start = chunk.start, end = chunk.end, ?delay, %error, "retrying download range");
                    })
                    .await?;
                let progress = completed.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
                activity.progress(progress, total);
                Ok::<(), anyhow::Error>(())
            }
        })
        .buffer_unordered(connection_count())
        .try_collect::<()>()
        .await?;
    Ok(())
}

async fn fetch_range(
    client: &reqwest_middleware::ClientWithMiddleware,
    url: &str,
    destination: &Path,
    total: u64,
    chunk: Chunk,
    read_timeout: Duration,
) -> Result<()> {
    let response = tokio::time::timeout(
        read_timeout,
        client
            .get(url)
            .header(
                header::RANGE,
                format!("bytes={}-{}", chunk.start, chunk.end),
            )
            .header(header::ACCEPT_ENCODING, "identity")
            .send(),
    )
    .await
    .context("download range request timed out")??
    .error_for_status()?;
    ensure!(
        response.status() == StatusCode::PARTIAL_CONTENT,
        "download range returned status {}, expected 206 Partial Content",
        response.status()
    );
    let expected = format!("bytes {}-{}/{}", chunk.start, chunk.end, total);
    let actual = response
        .headers()
        .get(header::CONTENT_RANGE)
        .context("download range omitted Content-Range")?
        .to_str()?;
    if actual != expected {
        bail!("download range returned {actual}, expected {expected}");
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(destination)
        .await?;
    file.seek(std::io::SeekFrom::Start(chunk.start)).await?;
    write_range_stream(file, chunk.len(), read_timeout, response.bytes_stream()).await
}

async fn write_range_stream<S, B, E>(
    file: tokio::fs::File,
    expected_len: u64,
    read_timeout: Duration,
    mut body: S,
) -> Result<()>
where
    S: futures::Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
{
    let mut file = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
    let mut received: u64 = 0;
    while let Some(bytes) = tokio::time::timeout(read_timeout, body.next())
        .await
        .context("download range read timed out")?
    {
        let bytes = bytes?;
        let data = bytes.as_ref();
        let next_received = received
            .checked_add(data.len() as u64)
            .context("download range byte count overflowed")?;
        ensure!(
            next_received <= expected_len,
            "download range exceeded expected {expected_len} bytes (received {next_received})"
        );
        file.write_all(data).await?;
        received = next_received;
    }
    file.flush().await?;
    ensure!(
        received == expected_len,
        "download range ended after {received} of {expected_len} bytes"
    );
    Ok(())
}

/// Writes one attempt's body into `destination` from byte `start`.
///
/// `remaining` is how many bytes this attempt must deliver: the source reports
/// a shorter length when it serves a range that begins at `start`. A failed
/// attempt still flushes, because `start` of the next attempt is the length of
/// the file on disk, not the number of bytes this attempt counted.
async fn write_stream<S, B, E>(
    activity: &Activity,
    destination: &Path,
    start: u64,
    remaining: Option<u64>,
    read_timeout: Duration,
    mut body: S,
) -> Result<()>
where
    S: futures::Stream<Item = std::result::Result<B, E>> + Unpin,
    B: AsRef<[u8]>,
    E: std::error::Error + Send + Sync + 'static,
{
    let file = if start == 0 {
        tokio::fs::File::create(destination).await?
    } else {
        tokio::fs::OpenOptions::new()
            .append(true)
            .open(destination)
            .await
            .context("download resume target is missing")?
    };
    let total = remaining.map(|remaining| start + remaining).unwrap_or(0);
    let mut output = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
    let mut completed: u64 = 0;
    let mut reported = 0;
    let mut last_report = Instant::now();
    let mut failure = None;
    loop {
        let next = match tokio::time::timeout(read_timeout, body.next()).await {
            Ok(next) => next,
            Err(_) => {
                failure = Some(anyhow::anyhow!("download read timed out"));
                break;
            }
        };
        let Some(bytes) = next else { break };
        let bytes = match bytes {
            Ok(bytes) => bytes,
            Err(error) => {
                failure = Some(anyhow::Error::new(error));
                break;
            }
        };
        let data = bytes.as_ref();
        let Some(next_completed) = completed.checked_add(data.len() as u64) else {
            failure = Some(anyhow::anyhow!("download byte count overflowed"));
            break;
        };
        if let Some(remaining) = remaining
            && next_completed > remaining
        {
            failure = Some(anyhow::anyhow!(
                "download exceeded the announced {remaining} bytes (received {next_completed})"
            ));
            break;
        }
        if let Err(error) = output.write_all(data).await {
            failure = Some(error.into());
            break;
        }
        completed = next_completed;
        if last_report.elapsed() >= PROGRESS_INTERVAL {
            activity.progress(start + completed, total);
            reported = completed;
            last_report = Instant::now();
        }
    }
    // Flush in every path: the next attempt appends after what is on disk.
    let flushed = output.flush().await;
    if reported != completed {
        activity.progress(start + completed, total);
    }
    match failure {
        Some(error) => {
            flushed?;
            Err(error)
        }
        None => {
            flushed?;
            ensure!(
                remaining.is_none_or(|remaining| completed == remaining),
                "download ended after {} of {total} bytes",
                start + completed
            );
            Ok(())
        }
    }
}

fn backoff(max_retries: usize) -> ExponentialBuilder {
    ExponentialBuilder::default()
        .with_min_delay(RETRY_MIN_DELAY)
        .with_max_delay(RETRY_MAX_DELAY)
        .with_max_times(max_retries)
        .with_jitter()
}

fn connection_count() -> usize {
    std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(8)
        .saturating_mul(2)
        .clamp(8, 32)
}

/// Decides whether another attempt can succeed.
///
/// A response status (404, 403, 416) repeats itself, so it is not retried. A
/// connection, a timeout, a body that ended early, or a decode fault can clear
/// up on its own and is retried; an error without a `reqwest` cause is a short
/// read or a stalled stream, which a resumed attempt also corrects.
fn retryable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<reqwest::Error>())
        .is_none_or(|error| {
            error.is_timeout() || error.is_connect() || error.is_body() || error.is_decode()
        })
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// A source that announces a length and then ends early must be asked for
    /// the rest of it, not for the whole artifact again.
    #[tokio::test]
    async fn a_resumed_source_is_asked_for_the_bytes_that_are_missing() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("artifact.bin");
        let activity = Activity::start("resume".to_owned());
        let attempts = Arc::new(AtomicU64::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let source = {
            let attempts = Arc::clone(&attempts);
            let requests = Arc::clone(&requests);
            move |start: u64, total: Option<u64>| {
                let attempt = attempts.fetch_add(1, Ordering::Relaxed);
                requests.lock().unwrap().push((start, total));
                async move {
                    let total = total.unwrap_or(8);
                    let remaining = total - start;
                    // The first attempt stops halfway and reports the length it
                    // was told to deliver.
                    let delivered = if attempt == 0 {
                        remaining / 2
                    } else {
                        remaining
                    };
                    Ok::<_, anyhow::Error>(stream::iter([Ok::<_, std::io::Error>(
                        vec![0x11_u8; delivered as usize],
                    )]))
                    .map(|stream| (Some(remaining), stream))
                }
            }
        };

        receive_resumable(
            &activity,
            &destination,
            source,
            |_| true,
            Duration::from_secs(5),
            3,
        )
        .await
        .unwrap();

        assert_eq!(tokio::fs::read(&destination).await.unwrap(), [0x11_u8; 8]);
        assert_eq!(*requests.lock().unwrap(), vec![(0, None), (4, Some(8))]);
    }

    /// A short attempt keeps the bytes it wrote, and the next attempt appends
    /// after the file on disk rather than after the bytes it counted: the
    /// buffer of a failed attempt may never have reached the file.
    #[tokio::test]
    async fn a_resumed_attempt_appends_after_the_bytes_already_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact.bin");
        tokio::fs::write(&path, [0xAA_u8; 4]).await.unwrap();
        let activity = Activity::start("test".to_owned());
        let body = stream::iter([Ok::<_, std::io::Error>(vec![0x11_u8; 3])]);

        write_stream(&activity, &path, 4, Some(3), Duration::from_secs(5), body)
            .await
            .unwrap();

        assert_eq!(
            tokio::fs::read(&path).await.unwrap(),
            [0xAA, 0xAA, 0xAA, 0xAA, 0x11, 0x11, 0x11]
        );
    }

    /// A stream that ends before the announced length names both counts in its
    /// error and leaves the received bytes for the next attempt.
    #[tokio::test]
    async fn a_short_attempt_reports_both_counts_and_keeps_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("artifact.bin");
        let activity = Activity::start("test".to_owned());
        let body = stream::iter([Ok::<_, std::io::Error>(vec![0x11_u8; 5])]);

        let error = write_stream(&activity, &path, 0, Some(9), Duration::from_secs(5), body)
            .await
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("download ended after 5 of 9 bytes"),
            "{error}"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap().len(), 5);
    }

    #[tokio::test]
    async fn range_writer_rejects_oversized_body_before_overwriting_adjacent_chunk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("range.bin");
        tokio::fs::write(&path, [0xAAu8; 16]).await.unwrap();

        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .await
            .unwrap();
        file.seek(std::io::SeekFrom::Start(0)).await.unwrap();

        let oversized = stream::iter([
            Ok::<_, std::io::Error>(vec![0x11u8; 6]),
            Ok::<_, std::io::Error>(vec![0x22u8; 6]),
        ]);
        let err = write_range_stream(file, 8, Duration::from_secs(5), oversized)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("exceeded expected 8 bytes"));

        let contents = tokio::fs::read(&path).await.unwrap();
        assert_eq!(&contents[8..16], &[0xAAu8; 8]);
    }

    #[tokio::test]
    async fn range_writer_accepts_exact_chunk_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("range_ok.bin");
        tokio::fs::write(&path, [0xAAu8; 16]).await.unwrap();

        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .await
            .unwrap();
        file.seek(std::io::SeekFrom::Start(0)).await.unwrap();

        let exact = stream::iter([
            Ok::<_, std::io::Error>(vec![0x11u8; 5]),
            Ok::<_, std::io::Error>(vec![0x22u8; 3]),
        ]);
        write_range_stream(file, 8, Duration::from_secs(5), exact)
            .await
            .unwrap();

        let contents = tokio::fs::read(&path).await.unwrap();
        assert_eq!(&contents[0..5], &[0x11u8; 5]);
        assert_eq!(&contents[5..8], &[0x22u8; 3]);
        assert_eq!(&contents[8..16], &[0xAAu8; 8]);
    }
}
