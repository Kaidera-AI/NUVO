// Copyright 2026 Kaidera AI
// SPDX-License-Identifier: Apache-2.0

use std::{
    io::{Read, Write},
    path::Path,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use flate2::read::GzDecoder;
use reqwest::{Client, Url, redirect::Policy};
use ring::signature::{ED25519, UnparsedPublicKey};
use sha2::{Digest, Sha256, Sha512};
use tokio::time::{Instant, timeout_at};

use super::{Error, Version, write_error};

const CHECKSUMS: &str = "SHA256SUMS";
const SIGNATURE: &str = "SHA256SUMS.sig";
const NAMESPACE: &[u8] = b"nuvo-release";
const KEY_TYPE: &[u8] = b"ssh-ed25519";
const HASH_TYPE: &[u8] = b"sha512";
const ARMOR_BEGIN: &[u8] = b"-----BEGIN SSH SIGNATURE-----\n";
const ARMOR_END: &[u8] = b"\n-----END SSH SIGNATURE-----";
const INDEX_LIMIT: usize = 16 * 1024;
const PACKAGE_LIMIT: usize = 100 * 1024 * 1024;
const PROGRAM_LIMIT: u64 = 200 * 1024 * 1024;
const REDIRECT_LIMIT: usize = 5;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
const PACKAGE_TIMEOUT: Duration = Duration::from_secs(30 * 60);

pub(super) struct Source<'a> {
    base: &'a str,
    key: &'a str,
    client: Client,
}

impl<'a> Source<'a> {
    pub(super) fn new(base: &'a str, key: &'a str) -> Result<Self, Error> {
        let client = Client::builder()
            .user_agent("nuvo")
            .referer(false)
            .retry(reqwest::retry::never())
            .connect_timeout(CONNECT_TIMEOUT)
            .read_timeout(READ_TIMEOUT)
            .redirect(Policy::custom(|attempt| {
                if attempt.previous().len() <= REDIRECT_LIMIT && github(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("NUVO refused the release redirect")
                }
            }))
            .build()
            .map_err(|_| Error::NoConnection)?;
        Ok(Self { base, key, client })
    }

    pub(super) async fn latest(&self, platform: &str) -> Result<Asset, Error> {
        let deadline = Instant::now() + LIST_TIMEOUT;
        let latest = format!("{}/latest/download", self.base);
        // A release that appears between the two files gives a pair that does not fit: look again.
        for _ in 0..2 {
            let list = self
                .get(&format!("{latest}/{CHECKSUMS}"), INDEX_LIMIT, deadline)
                .await?;
            let signature = self
                .get(&format!("{latest}/{SIGNATURE}"), INDEX_LIMIT, deadline)
                .await?;
            if verify(&list, &signature, self.key).is_some() {
                return Asset::parse(&list, platform);
            }
        }
        Err(Error::NotGenuine)
    }

    pub(super) async fn download(&self, asset: &Asset) -> Result<Vec<u8>, Error> {
        let url = format!("{}/download/v{}/{}", self.base, asset.version, asset.file);
        let package = self
            .get(&url, PACKAGE_LIMIT, Instant::now() + PACKAGE_TIMEOUT)
            .await?;
        if !format!("{:x}", Sha256::digest(&package)).eq_ignore_ascii_case(&asset.checksum) {
            return Err(Error::NotGenuine);
        }
        Ok(package)
    }

    async fn get(&self, url: &str, limit: usize, deadline: Instant) -> Result<Vec<u8>, Error> {
        timeout_at(deadline, self.get_before(url, limit))
            .await
            .map_err(|_| Error::NoConnection)?
    }

    async fn get_before(&self, url: &str, limit: usize) -> Result<Vec<u8>, Error> {
        let url = Url::parse(url).map_err(|_| Error::NoConnection)?;
        if !github(&url) {
            #[cfg(test)]
            let local_fixture = url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
            #[cfg(not(test))]
            let local_fixture = false;
            if !local_fixture {
                return Err(Error::NoConnection);
            }
        }
        let mut response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|_| Error::NoConnection)?;
        if !response.status().is_success() {
            return Err(Error::NoConnection);
        }
        if response
            .content_length()
            .is_some_and(|len| len > limit as u64)
        {
            return Err(Error::NotGenuine);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| Error::NoConnection)? {
            if chunk.len() > limit - bytes.len() {
                return Err(Error::NotGenuine);
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

fn github(url: &Url) -> bool {
    url.scheme() == "https"
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.host_str().is_some_and(|host| {
            host == "github.com"
                || host
                    .strip_suffix(".githubusercontent.com")
                    .is_some_and(|subdomain| !subdomain.is_empty())
        })
}

pub(super) struct Asset {
    pub(super) version: Version,
    file: String,
    checksum: String,
}

impl Asset {
    fn parse(list: &[u8], platform: &str) -> Result<Self, Error> {
        let mut version = None;
        let mut found = None;
        for line in std::str::from_utf8(list)
            .map_err(|_| Error::NotGenuine)?
            .lines()
        {
            let (checksum, file) = line.split_once("  ").ok_or(Error::NotGenuine)?;
            let (number, system) = file
                .strip_prefix("nuvo-")
                .and_then(|s| s.strip_suffix(".tar.gz"))
                .and_then(|s| s.split_once('-'))
                .ok_or(Error::NotGenuine)?;
            let number = Version::parse(number).ok_or(Error::NotGenuine)?;
            if version.replace(number).is_some_and(|other| other != number)
                || system.is_empty()
                || !system
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                || checksum.len() != 64
                || !checksum.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(Error::NotGenuine);
            }
            if system == platform
                && found
                    .replace(Self {
                        version: number,
                        file: file.to_owned(),
                        checksum: checksum.to_owned(),
                    })
                    .is_some()
            {
                return Err(Error::NotGenuine);
            }
        }
        found.ok_or(Error::Unsupported)
    }
}

pub(super) fn unpack(
    package: &[u8],
    version: Version,
    mut output: impl Write,
    folder: &Path,
) -> Result<(), Error> {
    let mut archive = tar::Archive::new(GzDecoder::new(package));
    let expected = format!("nuvo-{version}/nuvo");
    let mut found = false;
    for entry in archive.entries().map_err(|_| Error::NotGenuine)? {
        let mut entry = entry.map_err(|_| Error::NotGenuine)?;
        if entry.path_bytes().as_ref() != expected.as_bytes() {
            continue;
        }
        let mut remaining = entry.size();
        if found || !entry.header().entry_type().is_file() || remaining > PROGRAM_LIMIT {
            return Err(Error::NotGenuine);
        }
        found = true;
        let mut buffer = [0; 8192];
        while remaining != 0 {
            let len = remaining.min(buffer.len() as u64) as usize;
            entry
                .read_exact(&mut buffer[..len])
                .map_err(|_| Error::NotGenuine)?;
            output
                .write_all(&buffer[..len])
                .map_err(|err| write_error(folder, &err))?;
            remaining -= len as u64;
        }
    }
    found.then_some(()).ok_or(Error::NotGenuine)
}

pub(super) fn verify(list: &[u8], armor: &[u8], key: &str) -> Option<()> {
    let mut key = key.split_ascii_whitespace();
    if key.next()?.as_bytes() != KEY_TYPE {
        return None;
    }
    let pin = STANDARD.decode(key.next()?).ok()?;
    let armor = armor.strip_suffix(b"\n").unwrap_or(armor);
    let encoded: Vec<_> = armor
        .strip_prefix(ARMOR_BEGIN)?
        .strip_suffix(ARMOR_END)?
        .iter()
        .copied()
        .filter(|&byte| byte != b'\n')
        .collect();
    let signature = STANDARD.decode(encoded).ok()?;
    let mut fields = signature.strip_prefix(b"SSHSIG\0\0\0\x01")?;
    let mut public = field(&mut fields)?;
    if public != pin
        || field(&mut public)? != KEY_TYPE
        || field(&mut fields)? != NAMESPACE
        || !field(&mut fields)?.is_empty()
        || field(&mut fields)? != HASH_TYPE
    {
        return None;
    }
    let key = field(&mut public)?;
    let mut signature = field(&mut fields)?;
    if key.len() != 32
        || !public.is_empty()
        || !fields.is_empty()
        || field(&mut signature)? != KEY_TYPE
    {
        return None;
    }
    let bytes = field(&mut signature)?;
    if !signature.is_empty() {
        return None;
    }
    UnparsedPublicKey::new(&ED25519, key)
        .verify(&signed_bytes(list, NAMESPACE), bytes)
        .ok()
}

fn field<'a>(input: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = input.split_at_checked(4)?;
    let length = u32::from_be_bytes(length.try_into().ok()?) as usize;
    let (value, rest) = rest.split_at_checked(length)?;
    *input = rest;
    Some(value)
}

pub(super) fn ssh_string(out: &mut Vec<u8>, value: &[u8]) {
    out.extend((value.len() as u32).to_be_bytes());
    out.extend(value);
}

pub(super) fn signed_bytes(list: &[u8], namespace: &[u8]) -> Vec<u8> {
    let mut signed = b"SSHSIG".to_vec();
    for field in [namespace, b"", HASH_TYPE, Sha512::digest(list).as_slice()] {
        ssh_string(&mut signed, field);
    }
    signed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_deadlines_cover_the_whole_operation() {
        assert_eq!(LIST_TIMEOUT, Duration::from_secs(60));
        assert_eq!(PACKAGE_TIMEOUT, Duration::from_secs(30 * 60));
        let source = Source::new("http://127.0.0.1", "").unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let expired = Instant::now() - Duration::from_secs(1);
        assert!(matches!(
            runtime.block_on(source.get("http://127.0.0.1", 10, expired)),
            Err(Error::NoConnection)
        ));
    }

    #[test]
    fn only_the_release_hosts_use_https_without_credentials() {
        for url in [
            "https://github.com/a",
            "https://release-assets.githubusercontent.com/a",
            "https://a.b.githubusercontent.com/a",
        ] {
            assert!(github(&Url::parse(url).unwrap()), "{url}");
        }
        for url in [
            "https://example.com/a",
            "http://github.com/a",
            "http://release-assets.githubusercontent.com/a",
            "https://githubusercontent.com/a",
            "https://github.com.example.com/a",
            "https://fakegithubusercontent.com/a",
            "https://user:secret@github.com/a",
            "https://github.com:444/a",
        ] {
            assert!(!github(&Url::parse(url).unwrap()), "{url}");
        }
    }
}
