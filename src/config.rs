//! The settings file (TOML). `kv-cache-lru.example.toml` shows every setting with its default. The environment can give
//! the address of S3, which holds a secret, in its place.

use crate::blocks::cut;
use crate::blocks::press::Compression;
use crate::policy::{LEVELS, Policy};
use crate::tiers::s3::address::Address;
use crate::units::{Size, Span};
use serde::Deserialize;
use std::path::{Path, PathBuf};

const DAY: u64 = 86_400_000;

/// The address of S3, in place of `s3.url`, and the bucket of every model, when the address names none.
const S3_URL: &str = "KV_CACHE_LRU_S3_URL";
const S3_BUCKET: &str = "KV_CACHE_LRU_S3_BUCKET";

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Holds the metadata and, with a `[disk]` section, the contents.
    pub dir: PathBuf,
    pub socket: PathBuf,
    /// Address of `/metrics`, empty for none.
    pub metrics: String,
    /// Everything is deleted at this age, used or not.
    pub max_age: Span,
    /// Time after which a use counts half in the score that says who leaves first.
    pub half_life: Span,
    /// Age at which what is in RAM is copied lower, so that leaving RAM costs nothing and a crash loses little.
    pub write_after: Span,
    /// How long a stop waits for what is only in RAM to be copied lower.
    pub farewell: Span,
    /// Average size of the blocks that contents are cut in.
    pub block: Size,
    /// For every level that does not choose its own.
    pub compression: Compression,
    /// Smaller contents are not compressed.
    pub compress_from: Size,
    pub ram: Ram,
    pub disk: Option<Disk>,
    pub s3: Option<S3>,
    pub guarantee: Guarantee,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ram {
    pub max: Size,
    pub idle: Span,
    pub min_tokens: u64,
    pub compression: Option<Compression>,
    pub compress_from: Option<Size>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Disk {
    pub max: Size,
    pub idle: Span,
    pub min_tokens: u64,
    pub min_gain: f64,
    /// Free space always left to the rest of the machine.
    pub min_free: Size,
    pub compression: Option<Compression>,
    pub compress_from: Option<Size>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3 {
    /// `s3://KEY:SECRET@SERVICE/BUCKET/FOLDER`. Without a bucket, each model has its own.
    pub url: Address,
    pub max: Size,
    pub idle: Span,
    pub min_tokens: u64,
    pub min_gain: f64,
    /// `false` allows contents in clear when `KV_CACHE_LRU_KEY` is not set.
    pub encrypt: bool,
    pub compression: Option<Compression>,
    pub compress_from: Option<Size>,
}

/// How long a user's context is sure to stay, in RAM or lower.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Guarantee {
    /// For the requests that ask for nothing, counted from the last use; zero for none.
    pub default: Span,
    /// The longest a request can ask for.
    pub longest: Span,
    /// Part of each level that guaranteed contexts can take.
    pub share: f64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            dir: "/var/lib/kv-cache-lru".into(),
            socket: "/run/kv-cache-lru/kv.sock".into(),
            metrics: "0.0.0.0:8888".into(),
            max_age: Span(30 * DAY),
            half_life: Span(600_000),
            write_after: Span(10_000),
            farewell: Span(8_000),
            block: Size(16 << 10),
            compression: Compression::None,
            compress_from: Size(16 << 20),
            ram: Ram::default(),
            disk: None,
            s3: None,
            guarantee: Guarantee::default(),
        }
    }
}

impl Default for Ram {
    fn default() -> Self {
        Ram { max: Size(8 << 30), idle: Span(DAY / 24), min_tokens: 0, compression: None, compress_from: None }
    }
}

impl Default for Disk {
    fn default() -> Self {
        Disk {
            max: Size(20 << 30),
            idle: Span(7 * DAY),
            min_tokens: 1024,
            min_gain: 2.0,
            min_free: Size(20 << 30),
            compression: None,
            compress_from: None,
        }
    }
}

impl Default for S3 {
    fn default() -> Self {
        S3 {
            url: Address::default(),
            max: Size(200 << 30),
            idle: Span(30 * DAY),
            min_tokens: 1024,
            min_gain: 2.0,
            encrypt: true,
            compression: None,
            compress_from: None,
        }
    }
}

impl Default for Guarantee {
    fn default() -> Self {
        Guarantee { default: Span(0), longest: Span(7 * DAY), share: 0.5 }
    }
}

impl Config {
    /// The settings of a file and of the environment.
    pub fn read(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))?;
        Config::gather(&text, |name| std::env::var(name).ok()).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// The settings of a file alone.
    pub fn parse(text: &str) -> Result<Config, String> {
        Config::gather(text, |_| None)
    }

    fn gather(text: &str, variable: impl Fn(&str) -> Option<String>) -> Result<Config, String> {
        // not the error as it shows itself, which quotes the line: it can hold a secret
        let refused = |error: toml::de::Error| {
            let line = error.span().and_then(|span| text.get(..span.start)).map_or(1, |before| before.split('\n').count());
            format!("line {line}: {}", error.message())
        };
        let mut config: Config = toml::from_str(text).map_err(refused)?;
        let given = |name| variable(name).filter(|value| !value.trim().is_empty());
        if let Some(url) = given(S3_URL) {
            config.s3.get_or_insert_default().url = url.try_into().map_err(|error| format!("{S3_URL}: {error}"))?;
        }
        if let Some(bucket) = given(S3_BUCKET) {
            config.name_bucket(bucket.trim()).map_err(|error| format!("{S3_BUCKET}: {error}"))?;
        }
        config.check()?;
        Ok(config)
    }

    fn name_bucket(&mut self, bucket: &str) -> Result<(), String> {
        let address = &mut self.s3.as_mut().ok_or("the address of S3 is not given")?.url;
        if bucket.contains('/') {
            return Err("the name of a bucket has no /".into());
        }
        if !address.bucket.is_empty() && address.bucket != bucket {
            return Err(format!("the address of S3 already names a bucket, {}", address.bucket));
        }
        address.bucket = bucket.into();
        Ok(())
    }

    fn check(&self) -> Result<(), String> {
        let gains = [self.disk.as_ref().map(|disk| disk.min_gain), self.s3.as_ref().map(|s3| s3.min_gain)];
        if gains.iter().flatten().any(|gain| !gain.is_finite() || *gain < 0.0) {
            return Err("min_gain must be a positive number".into());
        }
        if !cut::AVERAGES.contains(&self.block.0) {
            return Err("block must be between 4KiB and 256KiB".into());
        }
        if !(0.0..=1.0).contains(&self.guarantee.share) {
            return Err("guarantee.share must be between 0 and 1".into());
        }
        if self.guarantee.longest.0 > self.max_age.0 || self.guarantee.default.0 > self.guarantee.longest.0 {
            return Err("guarantee.default <= guarantee.longest <= max_age is expected".into());
        }
        if self.s3.as_ref().is_some_and(|s3| s3.url == Address::default()) {
            return Err(format!("s3.url or {S3_URL} must give the address of S3, s3://KEY:SECRET@SERVICE/"));
        }
        Ok(())
    }

    /// The rules of each level, in the order of `Level::ALL`.
    pub fn policies(&self) -> [Policy; LEVELS] {
        // what a level does not choose follows the general settings
        let level = |compression: Option<Compression>, compress_from: Option<Size>| Policy {
            compression: compression.unwrap_or(self.compression),
            compress_from: compress_from.unwrap_or(self.compress_from).0,
            ..Policy::UNUSED
        };
        let ram = Policy {
            max: self.ram.max.0,
            idle: self.ram.idle.0,
            min_tokens: self.ram.min_tokens,
            ..level(self.ram.compression, self.ram.compress_from)
        };
        let disk = self.disk.as_ref().map_or(Policy::UNUSED, |disk| Policy {
            max: disk.max.0,
            idle: disk.idle.0,
            min_tokens: disk.min_tokens,
            min_gain: disk.min_gain,
            ..level(disk.compression, disk.compress_from)
        });
        let s3 = self.s3.as_ref().map_or(Policy::UNUSED, |s3| Policy {
            max: s3.max.0,
            idle: s3.idle.0,
            min_tokens: s3.min_tokens,
            min_gain: s3.min_gain,
            ..level(s3.compression, s3.compress_from)
        });
        [ram, disk, s3]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_shows_the_defaults() {
        let example = Config::parse(include_str!("../kv-cache-lru.example.toml")).unwrap();
        let sections = "[disk]\n[s3]\nurl = \"s3://KEY:SECRET@s3.example.com/?region=eu\"";
        assert_eq!(format!("{example:?}"), format!("{:?}", Config::parse(sections).unwrap()));
    }

    #[test]
    fn a_level_without_its_section_is_not_used() {
        let config = Config::parse("[ram]\nmax = \"1GiB\"").unwrap();
        let [ram, disk, s3] = config.policies();
        assert_eq!((ram.max, disk.max, s3.max), (1 << 30, 0, 0));
    }

    #[test]
    fn a_level_compresses_as_all_do_unless_it_says_otherwise() {
        let text = "compression = \"zstd\"\ncompress_from = \"1MiB\"
            [ram]\ncompression = \"none\"\n[disk]\n[s3]\nurl = \"s3:///b\"\ncompression = \"zstd:9\"\ncompress_from = \"0B\"";
        let levels = Config::parse(text).unwrap().policies().map(|level| (level.compression, level.compress_from));
        assert_eq!(levels, [(Compression::None, 1 << 20), (Compression::Zstd(1), 1 << 20), (Compression::Zstd(9), 0)]);
    }

    #[test]
    fn refuses_what_cannot_hold() {
        for text in [
            "block = \"1KiB\"",
            "compression = \"gzip\"",
            "[ram]\nmaximum = \"1GiB\"",
            "[disk]\nmin_gain = -1.0",
            "[guarantee]\nshare = 1.5",
            "max_age = \"1d\"",
            "[guarantee]\ndefault = \"8d\"",
            "[s3]\nmax = \"1GiB\"",
            "[s3]\nbucket = \"b\"",
        ] {
            assert!(Config::parse(text).is_err(), "{text}");
        }
    }

    /// The address that the daemon gets from a file and from these variables.
    fn address(text: &str, url: &str, bucket: &str) -> Result<Address, String> {
        let given = |name: &str| Some(if name == S3_URL { url } else { bucket }.to_string());
        Config::gather(text, given).map(|config| config.s3.map(|s3| s3.url).unwrap_or_default())
    }

    #[test]
    fn the_environment_gives_the_address_of_s3_or_the_name_of_its_bucket() {
        let file = "[s3]\nmax = \"1GiB\"\nurl = \"s3://KEY:SECRET@file\"";
        assert_eq!(address("", "", ""), Ok(Address::default()), "no S3");
        assert_eq!(address("", "s3://KEY:SECRET@other/b", "").unwrap().service(), "https://other");
        assert_eq!(address(file, "s3://KEY:SECRET@other", "").unwrap().service(), "https://other");
        let named = address(file, "", "models").unwrap();
        assert_eq!((&*named.service(), &*named.bucket), ("https://file", "models"));
        assert_eq!(address("", "s3://KEY:SECRET@other/models/here", "models").unwrap().folder, "here");
        for (url, bucket) in [("", "models"), ("s3://KEY:SECRET@other/b", "models"), ("s3://other", "a/b"), ("other", "")] {
            assert!(address("", url, bucket).unwrap_err().contains("KV_CACHE_LRU_S3_"), "{url} {bucket}");
        }
    }

    #[test]
    fn an_error_tells_the_line_without_the_secret_in_it() {
        for line in ["url = \"s3://KEY:SECRET@host", "url = \"s3://KEY:SECRET@host?ssl=no\"", "link = \"s3://KEY:SECRET@host\""] {
            let error = Config::parse(&format!("block = \"16KiB\"\n[s3]\n{line}\n")).unwrap_err();
            assert!(error.starts_with("line 3: ") && !error.contains("SECRET"), "{error}");
        }
    }
}
