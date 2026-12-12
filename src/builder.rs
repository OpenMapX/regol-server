//! GOL builds: the child process, disk preflight, backoff, fingerprint and the
//! PBF replication timestamp.

use std::{
    fs::File,
    io::{self, Read},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime},
};

use regol::build::BuildOptions;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

/// The first retry after a failed build.
pub const BACKOFF_MIN: Duration = Duration::from_secs(5 * 60);
/// The longest wait between retries.
pub const BACKOFF_MAX: Duration = Duration::from_secs(6 * 60 * 60);

/// The wait after `failures` consecutive failed builds: 5 min, doubling up to 6 h.
pub fn backoff(failures: u32) -> Duration {
    let doublings = failures.saturating_sub(1).min(16);
    BACKOFF_MIN.saturating_mul(1 << doublings).min(BACKOFF_MAX)
}

/// Free space a build needs: the new GOL (about 1.75 × the PBF) next to the old one.
pub fn required_space(pbf_size: u64) -> u64 {
    pbf_size.saturating_mul(5) / 2
}

/// The options that shape a GOL. The memory limit only decides when to spill
/// to disk, so it is set per build and is not part of the fingerprint.
pub fn build_options(memory_limit_mib: Option<u64>) -> Result<BuildOptions, String> {
    let memory_limit_bytes = memory_limit_mib
        .map(|mib| {
            mib.checked_mul(1024 * 1024)
                .ok_or_else(|| format!("memory limit of {mib} MiB is too large"))
        })
        .transpose()?;
    Ok(BuildOptions {
        memory_limit_bytes,
        ..BuildOptions::default()
    })
}

/// What a GOL depends on besides its source: a change triggers a rebuild.
pub fn fingerprint() -> String {
    let options = build_options(None).expect("no memory limit");
    format!(
        "regol-server {}; regol {}; {options:?}",
        crate::SERVER_VERSION,
        crate::REGOL_VERSION
    )
}

/// The host services the lifecycle uses, injectable for tests.
pub trait Env: Send + 'static {
    fn now(&self) -> SystemTime;
    /// Bytes available to an unprivileged process in `dir`.
    fn free_space(&self, dir: &Path) -> io::Result<u64>;
    fn build(&self, job: Build<'_>) -> Result<(), String>;
    fn sync_gol(&self, file: &File) -> io::Result<()> {
        file.sync_all()
    }
}

/// The input is already open and has passed the poll identity check.
pub struct Build<'a> {
    pub pbf: File,
    pub staging: &'a mut tempfile::TempDir,
    pub lock: &'a File,
    pub memory_limit_mib: u64,
    pub timeout: Duration,
    pub stopping: &'a AtomicBool,
}

impl Build<'_> {
    pub fn out(&self) -> PathBuf {
        self.staging.path().join("snapshot.gol")
    }
}

pub struct SystemEnv {
    pub exe: PathBuf,
}

impl SystemEnv {
    pub fn current() -> io::Result<Self> {
        Ok(Self {
            exe: std::env::current_exe()?,
        })
    }
}

impl Env for SystemEnv {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    fn free_space(&self, dir: &Path) -> io::Result<u64> {
        let stat = rustix::fs::statvfs(dir)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_frsize))
    }

    fn build(&self, job: Build<'_>) -> Result<(), String> {
        let mut command = Command::new(&self.exe);
        command
            .arg("build")
            .arg("/proc/self/fd/0")
            .arg(job.out())
            .stdin(Stdio::from(job.pbf))
            .arg("--memory-limit-mib")
            .arg(job.memory_limit_mib.to_string());
        // Keep the directory locked even if the parent is killed during a build.
        let lock = job.lock.try_clone().map_err(|e| e.to_string())?;
        #[cfg(target_os = "linux")]
        let parent = rustix::process::getpid();
        // SAFETY: only async-signal-safe descriptor operations and direct
        // Linux syscalls run after fork. No allocation or parent locks.
        unsafe {
            command.pre_exec(move || {
                #[cfg(target_os = "linux")]
                {
                    use rustix::process::{Signal, getppid, set_parent_process_death_signal};
                    set_parent_process_death_signal(Some(Signal::KILL))?;
                    // A parent that died before prctl cannot send the signal.
                    if getppid() != Some(parent) {
                        return Err(io::Error::from_raw_os_error(
                            rustix::io::Errno::SRCH.raw_os_error(),
                        ));
                    }
                }
                rustix::io::fcntl_setfd(&lock, rustix::io::FdFlags::empty()).map_err(Into::into)
            });
        }
        let mut child = command
            .spawn()
            .map_err(|e| format!("cannot start the build: {e}"))?;
        // An unwinding parent or a failed wait cannot prove the child is done.
        job.staging.disable_cleanup(true);
        let started = Instant::now();
        let failure = loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    job.staging.disable_cleanup(false);
                    return if status.success() {
                        Ok(())
                    } else {
                        Err(format!("the build process failed ({status})"))
                    };
                }
                Ok(None) => {}
                Err(e) => break format!("cannot wait for the build: {e}"),
            }
            if job.stopping.load(Ordering::Acquire) {
                break "build interrupted by shutdown".into();
            }
            let remaining = job.timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                break format!("build timed out after {} seconds", job.timeout.as_secs());
            }
            std::thread::park_timeout(remaining.min(Duration::from_millis(100)));
        };
        // A child may exit between try_wait and kill. Reap in either case.
        let kill = child.kill();
        let wait = child.wait();
        if wait.is_ok() {
            job.staging.disable_cleanup(false);
        }
        if let Err(e) = kill.and(wait) {
            return Err(format!("{failure}; stopping the child: {e}"));
        }
        Err(failure)
    }
}

/// Best-effort preference for an individual Linux OOM kill. A group kill can
/// still take down both the parent and the child.
pub fn prefer_oom_kill() -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        std::fs::write("/proc/self/oom_score_adj", "1000")
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(())
    }
}

/// UTC time as Overpass writes it, for example `2026-12-11T20:00:00Z`.
pub fn rfc3339(time: SystemTime) -> String {
    OffsetDateTime::from(time)
        .replace_nanosecond(0)
        .expect("zero nanoseconds")
        .format(&Rfc3339)
        .expect("format a UTC time")
}

/// The inverse of [`rfc3339`].
pub fn parse_rfc3339(text: &str) -> Result<SystemTime, String> {
    OffsetDateTime::parse(text, &Rfc3339)
        .map(SystemTime::from)
        .map_err(|e| format!("{text:?} is not an RFC 3339 time: {e}"))
}

/// The `osmosis_replication_timestamp` of a PBF's header block, if it has one.
pub fn replication_timestamp(file: &mut File) -> io::Result<Option<String>> {
    let mut length = [0; 4];
    file.read_exact(&mut length)?;
    let header: pbf::BlobHeader = decode(read(file, u32::from_be_bytes(length), 64 << 10)?)?;
    if header.r#type != "OSMHeader" {
        return Err(invalid("the PBF does not start with a header block"));
    }
    let size = u32::try_from(header.datasize).map_err(|_| invalid("negative blob size"))?;
    let blob: pbf::Blob = decode(read(file, size, 32 << 20)?)?;
    let data = match (blob.raw, blob.zlib_data) {
        (Some(raw), _) => raw,
        (None, Some(zlib)) => {
            let mut data = Vec::new();
            flate2::read::ZlibDecoder::new(zlib.as_slice())
                .take(32 << 20)
                .read_to_end(&mut data)?;
            data
        }
        (None, None) => return Err(invalid("unsupported header blob compression")),
    };
    let block: pbf::HeaderBlock = decode(data)?;
    block
        .osmosis_replication_timestamp
        .filter(|&seconds| seconds > 0)
        .map(|seconds| {
            OffsetDateTime::from_unix_timestamp(seconds)
                .map_err(|_| invalid("replication timestamp out of range"))
                .map(|time| rfc3339(time.into()))
        })
        .transpose()
}

fn read(file: &mut File, size: u32, max: u32) -> io::Result<Vec<u8>> {
    if size > max {
        return Err(invalid("PBF block too large"));
    }
    let mut buffer = vec![0; size as usize];
    file.read_exact(&mut buffer)?;
    Ok(buffer)
}

fn decode<M: prost::Message + Default>(bytes: Vec<u8>) -> io::Result<M> {
    M::decode(bytes.as_slice()).map_err(|e| invalid(&e.to_string()))
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

/// The parts of the OSM PBF format (`fileformat.proto`, `osmformat.proto`) read here.
mod pbf {
    #[derive(Clone, PartialEq, prost::Message)]
    pub struct BlobHeader {
        #[prost(string, tag = "1")]
        pub r#type: String,
        #[prost(int32, tag = "3")]
        pub datasize: i32,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct Blob {
        #[prost(bytes = "vec", optional, tag = "1")]
        pub raw: Option<Vec<u8>>,
        #[prost(bytes = "vec", optional, tag = "3")]
        pub zlib_data: Option<Vec<u8>>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    pub struct HeaderBlock {
        #[prost(int64, optional, tag = "32")]
        pub osmosis_replication_timestamp: Option<i64>,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn varint(mut value: u64, out: &mut Vec<u8>) {
        while value >= 0x80 {
            out.push(value as u8 | 0x80);
            value >>= 7;
        }
        out.push(value as u8);
    }

    fn bytes_field(field: u64, value: &[u8], out: &mut Vec<u8>) {
        varint(field << 3 | 2, out);
        varint(value.len() as u64, out);
        out.extend_from_slice(value);
    }

    /// A PBF that holds only a header block, its blob raw or zlib-compressed.
    fn header_only_pbf(timestamp: Option<u64>, zlib: bool) -> tempfile::NamedTempFile {
        let mut block = Vec::new();
        bytes_field(16, b"test", &mut block);
        if let Some(timestamp) = timestamp {
            varint(32 << 3, &mut block);
            varint(timestamp, &mut block);
        }
        let mut blob = Vec::new();
        if zlib {
            let mut encoder =
                flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
            encoder.write_all(&block).unwrap();
            varint(2 << 3, &mut blob);
            varint(block.len() as u64, &mut blob);
            bytes_field(3, &encoder.finish().unwrap(), &mut blob);
        } else {
            bytes_field(1, &block, &mut blob);
        }
        let mut header = Vec::new();
        bytes_field(1, b"OSMHeader", &mut header);
        varint(3 << 3, &mut header);
        varint(blob.len() as u64, &mut header);
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(&(header.len() as u32).to_be_bytes())
            .unwrap();
        file.write_all(&header).unwrap();
        file.write_all(&blob).unwrap();
        file
    }

    #[test]
    fn replication_timestamp_from_header_block() {
        for zlib in [false, true] {
            let pbf = header_only_pbf(Some(1_796_937_666), zlib);
            assert_eq!(
                replication_timestamp(&mut File::open(pbf.path()).unwrap())
                    .unwrap()
                    .as_deref(),
                Some("2026-12-10T21:21:06Z")
            );
            assert_eq!(
                replication_timestamp(&mut File::open(header_only_pbf(None, zlib).path()).unwrap())
                    .unwrap(),
                None
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn build_process_is_the_oom_killers_first_choice() {
        prefer_oom_kill().unwrap();
        assert_eq!(
            std::fs::read_to_string("/proc/self/oom_score_adj")
                .unwrap()
                .trim(),
            "1000"
        );
    }

    #[test]
    fn backoff_doubles_from_five_minutes_to_six_hours() {
        let minutes = |failures| backoff(failures).as_secs() / 60;
        assert_eq!(
            [1, 2, 3, 4, 5, 6, 7, 100].map(minutes),
            [5, 10, 20, 40, 80, 160, 320, 360]
        );
    }
}
