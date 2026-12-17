use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Config {
    pub osm_source: PathBuf,
    pub data_dir: PathBuf,
    pub listen: SocketAddr,
    pub max_timeout_seconds: u64,
    pub max_concurrent_queries: usize,
    pub queue_wait_seconds: u64,
    pub build_timeout_seconds: u64,
    pub build_memory_mib: u64,
    pub source_poll_seconds: u64,
}
/// The largest `REGOL_MAX_TIMEOUT_SECONDS`: an hour.
pub const MAX_TIMEOUT_SECONDS: u64 = 3600;

#[derive(Debug, thiserror::Error)]
#[error("invalid configuration {0}")]
pub struct ConfigError(pub String);

impl Config {
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(
            |k| std::env::var(k).ok(),
            Path::new("/sys/fs/cgroup/memory.max"),
        )
    }
    pub fn from_lookup(
        get: impl Fn(&str) -> Option<String>,
        cgroup_path: &Path,
    ) -> Result<Self, ConfigError> {
        let number = |key: &str, default: u64, zero: bool| {
            let n = get(key)
                .map(|v| v.parse::<u64>().map_err(|_| ConfigError(key.into())))
                .unwrap_or(Ok(default))?;
            if n == 0 && !zero {
                return Err(ConfigError(key.into()));
            }
            Ok(n)
        };
        let max_timeout_seconds = number("REGOL_MAX_TIMEOUT_SECONDS", 180, false)?;
        if max_timeout_seconds > MAX_TIMEOUT_SECONDS {
            return Err(ConfigError(format!(
                "REGOL_MAX_TIMEOUT_SECONDS: at most {MAX_TIMEOUT_SECONDS}"
            )));
        }
        // The spill threshold excludes worker buffers and the live query server.
        let memory = std::fs::read_to_string(cgroup_path)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|bytes| bytes / (1024 * 1024) / 4)
            .unwrap_or(2048)
            .max(1);
        let concurrency = number(
            "REGOL_MAX_CONCURRENT_QUERIES",
            std::thread::available_parallelism()
                .map(|n| n.get() as u64)
                .unwrap_or(1),
            false,
        )?;
        Ok(Self {
            osm_source: get("REGOL_OSM_SOURCE")
                .unwrap_or_else(|| "/osm/data.osm.pbf".into())
                .into(),
            data_dir: get("REGOL_DATA_DIR")
                .unwrap_or_else(|| "/var/lib/regol".into())
                .into(),
            listen: get("REGOL_LISTEN")
                .unwrap_or_else(|| "0.0.0.0:8080".into())
                .parse()
                .map_err(|_| ConfigError("REGOL_LISTEN".into()))?,
            max_timeout_seconds,
            max_concurrent_queries: usize::try_from(concurrency)
                .ok()
                .filter(|n| *n <= tokio::sync::Semaphore::MAX_PERMITS)
                .ok_or_else(|| ConfigError("REGOL_MAX_CONCURRENT_QUERIES".into()))?,
            queue_wait_seconds: number("REGOL_QUEUE_WAIT_SECONDS", 15, true)?,
            build_timeout_seconds: number("REGOL_BUILD_TIMEOUT_SECONDS", 6 * 3600, false)?,
            build_memory_mib: number("REGOL_BUILD_MEMORY_MIB", memory, false)?
                .min(u64::MAX / (1024 * 1024)),
            source_poll_seconds: number("REGOL_SOURCE_POLL_SECONDS", 300, false)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn config(vars: &[(&str, &str)], memory: &str) -> Result<Config, ConfigError> {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), memory).unwrap();
        Config::from_lookup(
            |k| {
                vars.iter()
                    .find(|(key, _)| *key == k)
                    .map(|(_, v)| v.to_string())
            },
            file.path(),
        )
    }
    #[test]
    fn defaults_apply() {
        let c = config(&[], "max").unwrap();
        assert_eq!(
            (
                c.max_timeout_seconds,
                c.queue_wait_seconds,
                c.source_poll_seconds
            ),
            (180, 15, 300)
        );
        assert_eq!(c.build_timeout_seconds, 21600);
        assert_eq!(c.osm_source.to_str(), Some("/osm/data.osm.pbf"));
    }
    #[test]
    fn build_memory_from_cgroup() {
        assert_eq!(config(&[], "8589934592").unwrap().build_memory_mib, 2048);
        assert_eq!(config(&[], "4294967296").unwrap().build_memory_mib, 1024);
        assert_eq!(config(&[], "max").unwrap().build_memory_mib, 2048);
        assert_eq!(
            config(&[("REGOL_BUILD_MEMORY_MIB", "3000")], "8589934592")
                .unwrap()
                .build_memory_mib,
            3000
        );
    }
    #[test]
    fn invalid_number_rejected() {
        assert!(
            config(&[("REGOL_MAX_TIMEOUT_SECONDS", "no")], "max")
                .unwrap_err()
                .to_string()
                .contains("REGOL_MAX_TIMEOUT_SECONDS")
        );
        let too_long = config(&[("REGOL_MAX_TIMEOUT_SECONDS", "3601")], "max").unwrap_err();
        assert!(too_long.to_string().contains("REGOL_MAX_TIMEOUT_SECONDS"));
        assert_eq!(
            config(&[("REGOL_MAX_TIMEOUT_SECONDS", "3600")], "max")
                .unwrap()
                .max_timeout_seconds,
            3600
        );
        for key in [
            "REGOL_MAX_TIMEOUT_SECONDS",
            "REGOL_MAX_CONCURRENT_QUERIES",
            "REGOL_BUILD_MEMORY_MIB",
            "REGOL_BUILD_TIMEOUT_SECONDS",
            "REGOL_SOURCE_POLL_SECONDS",
        ] {
            assert!(config(&[(key, "0")], "max").is_err());
        }
    }
}
