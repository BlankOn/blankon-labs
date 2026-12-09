//! Installing image versions from the master (job `InstallImage`, lab.proto)
//! and packing local test images.
//!
//! The stream is a `btrfs send` stream, zstd-compressed, then encrypted with
//! ChaCha20. Bytes go: source -> sha256 (over the encrypted bytes) -> decrypt
//! -> zstd decompress -> `btrfs receive @snapshots/images/`. The source is
//! a udpcast session when the job names one and udp-receiver is installed,
//! else (or when that fails) Node.FetchImage over the master connection.

use crate::layout::image_path;
use crate::reset;
use crate::run::{output, Runner};
use anyhow::{anyhow, bail, Context, Result};
use blankonlabs_proto::stream::{Cipher, Hasher};
use blankonlabs_proto::{install_image::Switch, InstallImage, Multicast};
use std::collections::HashSet;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

/// Records which image a system was made from; written by the master's capture.
pub const IMAGE_FILE: &str = "/etc/blankonlabs-image";

const BUF: usize = 256 * 1024;

/// The image the running system came from: the `name=` line of
/// /etc/blankonlabs-image, empty if there is none.
pub fn running_image() -> String {
    std::fs::read_to_string(IMAGE_FILE).map(|t| image_name(&t)).unwrap_or_default()
}

fn image_name(text: &str) -> String {
    crate::system::shell_var(text, "name").unwrap_or_default()
}

/// Where the stream comes from.
pub enum Source {
    /// A local file (`blankonlabs-agent image install`).
    File(PathBuf),
    /// The network: multicast if the job says so, else (or after that fails)
    /// FetchImage on the master connection, when there is one.
    Network { unicast: Option<(tokio::runtime::Handle, tonic::transport::Channel)> },
}

pub struct Done {
    pub message: String,
    pub reboot: bool,
}

/// Receives the image (unless it is already here), switches per `job.switch`,
/// and prunes old images. `progress(percent, message)` is called about once a
/// second while receiving.
pub fn install(r: &Runner, job: &InstallImage, source: Source, progress: &dyn Fn(u32, &str)) -> Result<Done> {
    check_name("image", &job.image)?;
    if !job.parent.is_empty() {
        check_name("parent", &job.parent)?;
    }
    let _lock = reset::lock()?;
    reset::require_adopted(r)?;
    let image = job.image.as_str();
    let dest = image_path(image);

    let had = dest.is_dir() && is_read_only(&dest);
    if had {
        r.note(&format!("{image} is already on this computer; not receiving it again"));
    } else {
        if dest.exists() {
            // btrfs receive makes the subvolume read-only only once it is
            // complete: a writable one is left over from an interrupted receive.
            r.note(&format!("deleting the incomplete {image} from an earlier attempt"));
            delete_subvol(&dest)?;
        }
        if job.stream.is_empty() {
            bail!(
                "this computer doesn't have {image} any more, and the master no longer keeps it to send; \
                 deploy a newer version"
            );
        }
        if job.remove_old_first {
            // Make room first: older versions go, except what the stream
            // builds on and the image the running system came from.
            let running = running_image();
            for name in old_images(&reset::list_images()?, &job.prune_prefix, &[image, &job.parent, &running]) {
                progress(0, &format!("Removing the old {name} to make room"));
                r.note(&format!("deleting old image {name} before receiving {image}"));
                delete_subvol(&image_path(&name))?;
            }
        }
        if !job.parent.is_empty() && !image_path(&job.parent).is_dir() {
            bail!(
                "this computer doesn't have {}, which {image} is a change to; it needs the whole image",
                job.parent
            );
        }
        Cipher::new(&job.key, &job.nonce).map_err(|e| anyhow!(e))?;
        if job.sha256.len() != 32 {
            bail!("the job's sha256 has {} bytes, not 32", job.sha256.len());
        }
        let (_, avail) = crate::system::space(crate::layout::TOP_MOUNT)?;
        if avail < job.size {
            bail!(
                "not enough free disk space for {image}: {} free, the stream alone is {}",
                human(avail),
                human(job.size)
            );
        }
        fetch(r, job, source, progress)?;
    }

    let (message, reboot) = match job.switch() {
        Switch::Unspecified => {
            let m = if had { format!("{image} was already on this computer") } else { format!("received {image}") };
            (m, false)
        }
        Switch::NextBoot | Switch::Now => {
            progress(100, &format!("Switching to {image}"));
            reset::switch_to(r, image)?;
            if job.switch() == Switch::Now {
                (format!("installed {image}; restarting now"), true)
            } else {
                (format!("installed {image}; starts at the next restart"), false)
            }
        }
    };
    let pruned = if job.remove_old_first {
        prune_all(r, image, &job.prune_prefix)
    } else {
        prune(r, image, &job.prune_prefix, job.keep)
    };
    if let Err(e) = pruned {
        eprintln!("pruning old images: {e:#}");
    }
    Ok(Done { message, reboot })
}

fn check_name(what: &str, name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        bail!("bad {what} name {name:?}");
    }
    Ok(())
}

fn fetch(r: &Runner, job: &InstallImage, source: Source, progress: &dyn Fn(u32, &str)) -> Result<()> {
    match source {
        Source::File(path) => {
            let mut f = std::fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
            receive(r, job, &mut f, "Reading the image", progress)
        }
        Source::Network { unicast } => {
            let mut failed = Vec::new();
            if let Some(m) = &job.multicast {
                match multicast(r, job, m, progress) {
                    Ok(()) => return Ok(()),
                    Err(e) => {
                        eprintln!("multicast receive of {} failed: {e:#}; fetching from the master", job.image);
                        failed.push(format!("by multicast: {e:#}"));
                    }
                }
            }
            let unicast = (|| {
                let Some((handle, channel)) = unicast else { bail!("no connection to the master") };
                let mut src = FetchReader::open(handle, channel, &job.stream)?;
                receive(r, job, &mut src, "Receiving from the master", progress)
            })();
            unicast.map_err(|e| {
                failed.push(format!("from the master: {e:#}"));
                anyhow!("couldn't receive {}: {}", job.image, failed.join("; "))
            })
        }
    }
}

fn multicast(r: &Runner, job: &InstallImage, m: &Multicast, progress: &dyn Fn(u32, &str)) -> Result<()> {
    let Some(prog) = find_program("udp-receiver") else { bail!("udp-receiver (udpcast) is not installed") };
    let route = output("ip", &["route", "get", &m.sender])?;
    let dev = route_dev(&route).ok_or_else(|| anyhow!("no route to {}: {}", m.sender, route.trim()))?;
    let portbase = m.portbase.to_string();
    let args = [
        "--portbase",
        &portbase,
        "--interface",
        &dev,
        "--nokbd",
        "--no-progress",
        "--start-timeout",
        "120",
        "--receive-timeout",
        "30",
    ];
    r.note(&format!("$ {} {}", prog.display(), args.join(" ")));
    let mut child = Command::new(&prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", prog.display()))?;
    let stdout = child.stdout.take().expect("piped");
    let stderr = collect(child.stderr.take().expect("piped"));
    let mut src = ChildReader { child, out: stdout };
    let res = receive(r, job, &mut src, "Receiving by multicast", progress);
    drop(src); // kills udp-receiver if it's still running
    res.map_err(|e| {
        // udp-receiver's own last words say why a session failed ("Receiver
        // error" when no sender answered within the start timeout).
        let log = stderr.join().unwrap_or_default();
        let last: Vec<&str> =
            log.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("Udp-receiver ")).collect();
        match last.last() {
            Some(l) => anyhow!("{e:#} (udp-receiver: {l})"),
            None => e,
        }
    })
}

/// udp-receiver's stdout; the process is killed when this is dropped.
struct ChildReader {
    child: Child,
    out: ChildStdout,
}

impl Read for ChildReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.out.read(buf)
    }
}

impl Drop for ChildReader {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Node.FetchImage from offset 0, as a blocking reader (runs on a blocking thread).
struct FetchReader {
    handle: tokio::runtime::Handle,
    stream: tonic::Streaming<blankonlabs_proto::ImageChunk>,
    buf: Vec<u8>,
    pos: usize,
}

impl FetchReader {
    fn open(handle: tokio::runtime::Handle, channel: tonic::transport::Channel, stream: &str) -> Result<FetchReader> {
        let req = blankonlabs_proto::FetchImageRequest { stream: stream.to_string(), offset: 0 };
        let mut client = blankonlabs_proto::node_client::NodeClient::new(channel);
        let resp = handle
            .block_on(tokio::time::timeout(Duration::from_secs(60), client.fetch_image(req)))
            .map_err(|_| anyhow!("the master didn't answer FetchImage within 60 s"))?
            .map_err(|s| anyhow!("FetchImage: {} ({:?})", s.message(), s.code()))?;
        Ok(FetchReader { handle, stream: resp.into_inner(), buf: Vec::new(), pos: 0 })
    }
}

impl Read for FetchReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            let next = self
                .handle
                .block_on(tokio::time::timeout(Duration::from_secs(60), self.stream.message()))
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "no data from the master for 60 s"))?
                .map_err(|s| io::Error::other(format!("FetchImage: {} ({:?})", s.message(), s.code())))?;
            match next {
                Some(c) => {
                    self.buf = c.data;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Feeds `src` through the pipeline into `btrfs receive`, checks it, and
/// verifies `job.image` appeared. On any failure, deletes whatever this
/// receive created.
fn receive(r: &Runner, job: &InstallImage, src: &mut dyn Read, label: &str, progress: &dyn Fn(u32, &str)) -> Result<()> {
    let dir = image_path("");
    let before: HashSet<String> = reset::list_images()?.into_iter().collect();
    r.note(&format!("$ btrfs receive {}", dir.display()));
    let mut child = Command::new("btrfs")
        .arg("receive")
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("starting btrfs receive")?;
    let out = collect(child.stdout.take().expect("piped"));
    let err = collect(child.stderr.take().expect("piped"));
    let mut stdin = child.stdin.take().expect("piped");

    let mut reporter = Reporter::new(label, job.size, progress);
    let piped = pipe(src, &mut stdin, job, &mut |n| reporter.bytes(n));
    drop(stdin);
    let status = child.wait().context("waiting for btrfs receive")?;
    let log = format!("{}{}", out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let created = received_names(&log);

    let checked = (|| {
        match (piped, status.success()) {
            (Ok(()), true) => {}
            (Ok(()), false) => bail!("btrfs receive failed ({status}): {}", tail(&log, 3)),
            (Err(e), true) => return Err(e),
            (Err(e), false) => bail!("{e:#} (btrfs receive: {})", tail(&log, 2)),
        }
        match created.as_slice() {
            [one] if one == &job.image => {}
            [] => bail!("btrfs receive made no subvolume"),
            other => bail!("the stream holds {}, not {}", other.join(", "), job.image),
        }
        let dest = image_path(&job.image);
        if !dest.is_dir() || !is_read_only(&dest) {
            bail!("{} did not appear in {} after btrfs receive", job.image, dir.display());
        }
        Ok(())
    })();
    if checked.is_err() {
        for name in created.iter().chain(std::iter::once(&job.image)) {
            let p = image_path(name);
            if !before.contains(name) && check_name("image", name).is_ok() && p.exists() {
                r.note(&format!("deleting the partial {name}"));
                if let Err(e) = delete_subvol(&p) {
                    eprintln!("deleting {}: {e:#}", p.display());
                }
            }
        }
    } else {
        reporter.finish();
    }
    checked
}

/// Collects a child's output on a thread.
fn collect<R: Read + Send + 'static>(mut r: R) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = r.read_to_end(&mut v);
        String::from_utf8_lossy(&v).into_owned()
    })
}

/// "At subvol X" (full stream) and "At snapshot X" (incremental) lines.
fn received_names(log: &str) -> Vec<String> {
    log.lines()
        .filter_map(|l| l.strip_prefix("At subvol ").or_else(|| l.strip_prefix("At snapshot ")))
        .map(|n| n.trim().to_string())
        .collect()
}

fn tail(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join(" / ")
}

/// Hashes, decrypts and counts what is read through it.
struct Decrypt<'a> {
    inner: &'a mut dyn Read,
    cipher: Cipher,
    hasher: Hasher,
    n: u64,
    eof: bool,
    progress: &'a mut dyn FnMut(u64),
}

impl Read for Decrypt<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let k = self.inner.read(buf)?;
        self.eof |= k == 0 && !buf.is_empty();
        self.hasher.update(&buf[..k]);
        self.cipher.apply(&mut buf[..k]);
        self.n += k as u64;
        (self.progress)(self.n);
        Ok(k)
    }
}

/// source -> sha256 -> decrypt -> zstd -> sink, then checks size and sha256.
fn pipe(src: &mut dyn Read, sink: &mut dyn Write, job: &InstallImage, progress: &mut dyn FnMut(u64)) -> Result<()> {
    let cipher = Cipher::new(&job.key, &job.nonce).map_err(|e| anyhow!(e))?;
    let mut dec = Decrypt { inner: src, cipher, hasher: Hasher::default(), n: 0, eof: false, progress };
    let copied = (|| -> Result<()> {
        let mut z = zstd::stream::read::Decoder::with_buffer(BufReader::with_capacity(BUF, &mut dec))?;
        let mut buf = vec![0u8; BUF];
        loop {
            let k = z.read(&mut buf).context("decompressing the image stream")?;
            if k == 0 {
                break;
            }
            sink.write_all(&buf[..k]).context("writing to btrfs receive")?;
        }
        sink.flush()?;
        Ok(())
    })();
    // Whatever follows the last zstd frame counts for size and hash too.
    // (After a failure, don't wait for the rest of a stream nobody can use.)
    let drained = if copied.is_ok() { io::copy(&mut dec, &mut io::sink()) } else { Ok(0) };
    if dec.eof && dec.n < job.size {
        // A short stream also breaks decompression; this is the real cause.
        bail!("the image stream is incomplete: got {} of {} bytes", dec.n, job.size);
    }
    copied?;
    drained.context("reading the image stream")?;
    if dec.n != job.size {
        bail!("the image stream is too long: got {} bytes, expected {}", dec.n, job.size);
    }
    if dec.hasher.finish().as_slice() != job.sha256.as_slice() {
        bail!("the image stream is damaged: its sha256 doesn't match");
    }
    Ok(())
}

/// Turns byte counts into `progress` calls about once a second.
struct Reporter<'a> {
    label: &'a str,
    size: u64,
    last: Option<Instant>,
    n: u64,
    progress: &'a dyn Fn(u32, &str),
}

impl<'a> Reporter<'a> {
    fn new(label: &'a str, size: u64, progress: &'a dyn Fn(u32, &str)) -> Reporter<'a> {
        Reporter { label, size, last: None, n: 0, progress }
    }
    fn bytes(&mut self, n: u64) {
        self.n = n;
        if self.last.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
            self.last = Some(Instant::now());
            self.report();
        }
    }
    fn report(&self) {
        let pct = (self.n.min(self.size) * 100).checked_div(self.size).unwrap_or(0) as u32;
        (self.progress)(pct, &progress_message(self.label, self.n, self.size));
    }
    fn finish(&mut self) {
        self.n = self.size;
        self.report();
    }
}

/// "Receiving from the master: 1,634 of 3,210 MB (50%)": whole MB, so it
/// visibly moves, and the percentage.
fn progress_message(label: &str, n: u64, size: u64) -> String {
    let pct = if size == 0 { 100 } else { (n.min(size) as u128 * 100 / size as u128) as u32 };
    if size < 1_000_000 {
        return format!("{label}: {} of {} kB ({pct}%)", group(n.div_ceil(1000)), group(size.div_ceil(1000)));
    }
    format!("{label}: {} of {} MB ({pct}%)", group(n / 1_000_000), group(size.div_ceil(1_000_000)))
}

/// 1634 -> "1,634".
fn group(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn human(b: u64) -> String {
    let (div, unit) = match b {
        1_000_000_000.. => (1e9, "GB"),
        1_000_000.. => (1e6, "MB"),
        _ => (1e3, "kB"),
    };
    format!("{:.1} {unit}", b as f64 / div)
}

/// Device in `ip route get` output: "10.77.9.1 dev enp0s3 src 10.77.9.2 uid 0".
fn route_dev(route: &str) -> Option<String> {
    let mut it = route.split_whitespace();
    while let Some(w) = it.next() {
        if w == "dev" {
            return it.next().map(str::to_string);
        }
    }
    None
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    let found = path
        .split(':')
        .chain(["/usr/bin", "/usr/sbin", "/usr/local/bin"])
        .map(|d| Path::new(d).join(name))
        .find(|p| p.is_file());
    found
}

fn is_read_only(p: &Path) -> bool {
    output("btrfs", &["property", "get", "-ts", s(p), "ro"])
        .map(|o| o.trim() == "ro=true")
        .unwrap_or(false)
}

fn delete_subvol(p: &Path) -> Result<()> {
    output("btrfs", &["subvolume", "delete", s(p)]).map(|_| ())
}

fn s(p: &Path) -> &str {
    p.to_str().expect("non-UTF-8 path")
}

// ------------------------------------------------------------------ pruning

/// Images to delete: those named `<prefix><integer>` beyond the newest
/// max(keep, 2), never one in `protect`.
fn to_prune(names: &[String], prefix: &str, keep: u32, protect: &[&str]) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut versions: Vec<(u64, &String)> = names
        .iter()
        .filter_map(|n| Some((n.strip_prefix(prefix)?.parse::<u64>().ok()?, n)))
        .collect();
    versions.sort_by_key(|v| std::cmp::Reverse(v.0));
    versions
        .into_iter()
        .skip(keep.max(2) as usize)
        .map(|(_, n)| n.clone())
        .filter(|n| !protect.contains(&n.as_str()))
        .collect()
}

/// Every image named `<prefix><number>` except `protect`.
fn old_images(names: &[String], prefix: &str, protect: &[&str]) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    names
        .iter()
        .filter(|n| n.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())))
        .filter(|n| !protect.contains(&n.as_str()))
        .cloned()
        .collect()
}

/// After installing with remove_old_first: only the new image and the one
/// the running system came from stay.
fn prune_all(r: &Runner, new: &str, prefix: &str) -> Result<()> {
    let running = running_image();
    for name in old_images(&reset::list_images()?, prefix, &[new, &running]) {
        r.note(&format!("deleting old image {name}"));
        delete_subvol(&image_path(&name))?;
    }
    Ok(())
}

fn prune(r: &Runner, new: &str, prefix: &str, keep: u32) -> Result<()> {
    let running = running_image();
    for name in to_prune(&reset::list_images()?, prefix, keep, &[new, &running]) {
        r.note(&format!("deleting old image {name}"));
        delete_subvol(&image_path(&name))?;
    }
    Ok(())
}

// ---------------------------------------------------------------- packing

/// Encrypts, hashes and counts what is written through it.
struct Encrypt<W: Write> {
    inner: W,
    cipher: Cipher,
    hasher: Hasher,
    n: u64,
    buf: Vec<u8>,
}

impl<W: Write> Write for Encrypt<W> {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.buf.clear();
        self.buf.extend_from_slice(b);
        self.cipher.apply(&mut self.buf);
        self.hasher.update(&self.buf);
        self.inner.write_all(&self.buf)?;
        self.n += b.len() as u64;
        Ok(b.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

pub struct Packed {
    pub key: Vec<u8>,
    pub nonce: Vec<u8>,
    pub size: u64,
    pub sha256: [u8; 32],
}

/// zstd-compresses and encrypts `src` into `out` with a new key.
fn pack_stream(src: &mut dyn Read, out: impl Write) -> Result<Packed> {
    let (key, nonce) = blankonlabs_proto::stream::new_key();
    let cipher = Cipher::new(&key, &nonce).map_err(|e| anyhow!(e))?;
    let enc = Encrypt { inner: out, cipher, hasher: Hasher::default(), n: 0, buf: Vec::new() };
    let mut z = zstd::stream::write::Encoder::new(enc, 3)?;
    io::copy(src, &mut z)?;
    let mut enc = z.finish()?;
    enc.flush()?;
    Ok(Packed { key: key.to_vec(), nonce: nonce.to_vec(), size: enc.n, sha256: enc.hasher.finish() })
}

/// `btrfs send [-p parent] snapshot | zstd | encrypt > out`. The image name a
/// node receives is the snapshot's directory name.
pub fn pack(snapshot: &Path, parent: Option<&Path>, out: &Path) -> Result<Packed> {
    let mut cmd = Command::new("btrfs");
    cmd.arg("send");
    if let Some(p) = parent {
        cmd.arg("-p").arg(p);
    }
    let mut child =
        cmd.arg(snapshot).stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().context("starting btrfs send")?;
    let mut stdout = child.stdout.take().expect("piped");
    let file = std::fs::File::create(out).with_context(|| format!("creating {}", out.display()))?;
    let packed = pack_stream(&mut stdout, io::BufWriter::with_capacity(BUF, file));
    let status = child.wait()?;
    if !status.success() {
        bail!("btrfs send failed ({status})");
    }
    packed
}

// -------------------------------------------------------------------- hex

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Result<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        bail!("odd number of hex digits");
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| anyhow!("not hex: {s:?}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_for(plain: &[u8]) -> (InstallImage, Vec<u8>) {
        let mut file = Vec::new();
        let p = pack_stream(&mut &plain[..], &mut file).unwrap();
        assert_eq!(p.size, file.len() as u64);
        let job = InstallImage {
            image: "test-v1".into(),
            size: p.size,
            sha256: p.sha256.to_vec(),
            key: p.key,
            nonce: p.nonce,
            ..Default::default()
        };
        (job, file)
    }

    fn plain() -> Vec<u8> {
        (0..3_000_000u32).map(|i| ((i * 7) % 253) as u8 ^ (i >> 12) as u8).collect()
    }

    /// A source that hands out small, uneven pieces, like a network.
    struct Trickle(Vec<u8>, usize);
    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.0.len() - self.1).min(1000 + self.1 % 3333);
            buf[..n].copy_from_slice(&self.0[self.1..self.1 + n]);
            self.1 += n;
            Ok(n)
        }
    }

    #[test]
    fn pipeline_round_trip() {
        let plain = plain();
        let (job, file) = job_for(&plain);
        assert_eq!(hex(&blankonlabs_proto::stream::Hasher::default().finish()).len(), 64);
        let mut out = Vec::new();
        let mut last = 0;
        pipe(&mut Trickle(file, 0), &mut out, &job, &mut |n| last = n).unwrap();
        assert_eq!(out, plain);
        assert_eq!(last, job.size);
    }

    #[test]
    fn pipeline_rejects_short_long_and_damaged() {
        let plain = plain();
        let (job, file) = job_for(&plain);

        let short = file[..file.len() - 100].to_vec();
        let e = pipe(&mut &short[..], &mut Vec::new(), &job, &mut |_| {}).unwrap_err();
        assert!(format!("{e:#}").contains("incomplete"), "{e:#}");

        let mut long = file.clone();
        long.extend_from_slice(b"junk");
        let e = pipe(&mut &long[..], &mut Vec::new(), &job, &mut |_| {}).unwrap_err();
        assert!(!format!("{e:#}").contains("incomplete"), "{e:#}");

        let mut bad_hash = job.clone();
        bad_hash.sha256[0] ^= 1;
        let e = pipe(&mut &file[..], &mut Vec::new(), &bad_hash, &mut |_| {}).unwrap_err();
        assert!(format!("{e:#}").contains("sha256"), "{e:#}");

        let mut flipped = file.clone();
        let mid = flipped.len() / 2;
        flipped[mid] ^= 0x55;
        assert!(pipe(&mut &flipped[..], &mut Vec::new(), &job, &mut |_| {}).is_err());

        let mut wrong_key = job.clone();
        wrong_key.key[0] ^= 1;
        assert!(pipe(&mut &file[..], &mut Vec::new(), &wrong_key, &mut |_| {}).is_err());
    }

    #[test]
    fn sink_failure_is_reported() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let (job, file) = job_for(&plain());
        let e = pipe(&mut &file[..], &mut Broken, &job, &mut |_| {}).unwrap_err();
        assert!(format!("{e:#}").contains("writing to btrfs receive"), "{e:#}");
    }

    #[test]
    fn old_images_to_remove() {
        let names: Vec<String> =
            ["vm-v1", "vm-v2", "vm-v3", "vm-v10", "vm-vx", "other-v1", "local-baseline"].iter().map(|s| s.to_string()).collect();
        assert_eq!(old_images(&names, "vm-v", &["vm-v3", "vm-v2", ""]), vec!["vm-v1", "vm-v10"]);
        assert!(old_images(&names, "", &[]).is_empty());
    }

    #[test]
    fn progress_messages() {
        assert_eq!(
            progress_message("Receiving by multicast", 1_634_500_000, 3_210_000_000),
            "Receiving by multicast: 1,634 of 3,210 MB (50%)"
        );
        assert_eq!(progress_message("Receiving from the master", 5_000_000, 300_000_000), "Receiving from the master: 5 of 300 MB (1%)");
        assert_eq!(progress_message("Reading the image", 369, 369), "Reading the image: 1 of 1 kB (100%)");
        assert_eq!(group(1_234_567), "1,234,567");
        assert_eq!(group(999), "999");
        assert_eq!(human(3_400_000_000), "3.4 GB");
        let calls = std::cell::RefCell::new(Vec::new());
        let cb = |p: u32, m: &str| calls.borrow_mut().push((p, m.to_string()));
        let mut r = Reporter::new("X", 1000, &cb);
        r.bytes(10);
        r.bytes(500); // within the same second: not reported
        r.finish();
        let calls = calls.into_inner();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0, 1);
        assert_eq!(calls[1].0, 100);
    }

    #[test]
    fn prune_choice() {
        let names: Vec<String> =
            ["image-1-v1", "image-1-v2", "image-1-v10", "image-1-v3", "image-1-vx", "local-baseline", "image-2-v1"]
                .iter()
                .map(|s| s.to_string())
                .collect();
        assert_eq!(to_prune(&names, "image-1-v", 2, &["image-1-v10"]), ["image-1-v2", "image-1-v1"]);
        // keep is at least 2
        assert_eq!(to_prune(&names, "image-1-v", 0, &[]), ["image-1-v2", "image-1-v1"]);
        assert_eq!(to_prune(&names, "image-1-v", 3, &[]), ["image-1-v1"]);
        // the running system's image stays
        assert_eq!(to_prune(&names, "image-1-v", 2, &["image-1-v1"]), ["image-1-v2"]);
        assert!(to_prune(&names, "", 2, &[]).is_empty());
    }

    #[test]
    fn parsing() {
        assert_eq!(route_dev("10.77.9.1 dev enp0s3 src 10.77.9.2 uid 0\n    cache\n").as_deref(), Some("enp0s3"));
        assert_eq!(route_dev("local 127.0.0.1 dev lo table local src 127.0.0.1"), Some("lo".into()));
        assert_eq!(route_dev("garbage"), None);
        assert_eq!(received_names("At subvol test-v1\n"), ["test-v1"]);
        assert_eq!(received_names("At snapshot test-v2\nsomething\n"), ["test-v2"]);
        assert_eq!(image_name("# made by blankonlabs-masterd\nname=image-1-v3\nbase=x\n"), "image-1-v3");
        assert_eq!(image_name("name=\"image-1-v3\"\n"), "image-1-v3");
        assert_eq!(image_name("other=1\n"), "");
        assert_eq!(unhex(&hex(&[0, 1, 0xab, 0xff])).unwrap(), [0, 1, 0xab, 0xff]);
        assert!(unhex("abc").is_err());
        assert!(check_name("image", "../x").is_err());
        assert!(check_name("image", "image-1-v3").is_ok());
    }
}
