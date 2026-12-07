use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use fs2::FileExt;
use getrandom::fill;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const PAIRING_SECONDS: u64 = 5 * 60;
const DEVICE_FILE_VERSION: u32 = 1;
/// How long a starting bridge waits for the device-file lock before giving up.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// Eight remembered browsers take about two KiB; a far larger file is not ours.
const MAX_DEVICE_FILE_BYTES: u64 = 64 * 1024;
/// How long a device must have had no open connection before the operator's
/// terminal may reclaim its slot. An open tab reconnects within about ten
/// seconds, so this keeps a briefly disconnected tab from losing its access.
const RECONNECT_GRACE_SECONDS: u64 = 30;

#[derive(Clone, Debug)]
pub(super) struct BrowserPairing {
    pub code: String,
    pub expires_at: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct BrowserDeviceStatus {
    pub paired_devices: usize,
    pub pending_pairings: usize,
    pub max_devices: usize,
    /// The highest limit a browser may choose: the operator's `--max-devices`.
    pub limit_ceiling: usize,
}

pub(super) struct Authentication {
    pub ticket: Option<String>,
    /// None means access lasts until this bridge closes or revokes the ticket.
    pub expires_at: Option<u64>,
    /// The ticket this connection holds, whether presented or newly issued.
    /// Used only to count live connections per device.
    pub ticket_digest: [u8; 32],
    pairing: Option<([u8; 32], u64)>,
}

/// Why a requested device limit was refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum LimitError {
    /// Lower than the devices and unspent links already counted.
    BelowUsed,
    /// Higher than the limit the operator chose when starting the bridge. A
    /// browser may tighten that limit but never raise it.
    AboveCeiling,
}

/// The slot freed to make room for an operator's pairing link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Reclaimed {
    /// The limit had room; nothing was revoked.
    Nothing,
    /// The oldest pairing link that nobody had used yet.
    UnusedLink,
    /// The device that had been disconnected longest.
    IdleDevice,
}

/// Why the operator could not get a pairing link.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Full {
    /// Devices that disconnected too recently to reclaim; they may be open
    /// tabs about to reconnect.
    pub reconnecting: usize,
}

struct Ticket {
    expires_at: Option<u64>,
    /// Open WebSocket connections authenticated with this ticket.
    live: usize,
    /// When `live` last dropped to zero, or when the ticket was issued.
    idle_since: Option<u64>,
    /// The normalized origin of the connection that paired this browser.
    origin: String,
    created_at: u64,
}

pub(super) struct BrowserAuthority {
    ticket_seconds: Option<u64>,
    max_devices: usize,
    /// The operator's `--max-devices` value, fixed for the bridge's lifetime.
    ceiling: usize,
    reconnect_grace: u64,
    pairings: HashMap<[u8; 32], u64>,
    tickets: HashMap<[u8; 32], Ticket>,
    /// Where paired browsers are remembered across bridge restarts, if the
    /// operator asked for it with `--remember-devices`.
    devices: Option<DeviceFile>,
}

impl BrowserAuthority {
    /// With `remembered`, browsers saved by an earlier run are restored,
    /// except those that expired, whose origin the check no longer accepts,
    /// or that exceed `max_devices`. The initial pairing link is `None` only
    /// when restored browsers already take every slot.
    pub fn new(
        ticket_seconds: Option<u64>,
        max_devices: usize,
        remembered: Option<Remembered<'_>>,
    ) -> Result<(Self, Option<BrowserPairing>), String> {
        let mut authority = Self {
            ticket_seconds,
            max_devices,
            ceiling: max_devices,
            reconnect_grace: RECONNECT_GRACE_SECONDS,
            pairings: HashMap::new(),
            tickets: HashMap::new(),
            devices: None,
        };
        if let Some((file, origin_allowed)) = remembered {
            let stored = file.load();
            authority.devices = Some(file);
            let dropped = authority.restore(stored, origin_allowed, unix_now());
            if dropped > 0 {
                eprintln!(
                    "Luvus Web: forgot {dropped} remembered browser(s) that expired, \
                     paired from an origin this bridge no longer allows, or exceed --max-devices."
                );
                authority.save();
            }
        }
        let initial = authority.create_pairing();
        if initial.is_none() && authority.tickets.is_empty() {
            return Err("browser device limit must allow initial pairing".to_string());
        }
        Ok((authority, initial))
    }

    /// Whether paired browsers outlive this bridge process.
    pub fn remembers(&self) -> bool {
        self.devices.is_some()
    }

    /// `origin` is the connection's normalized `Origin`, already allowed.
    pub fn authenticate(
        &mut self,
        code: Option<&str>,
        ticket: Option<&str>,
        origin: &str,
    ) -> Option<Authentication> {
        self.purge();
        // A valid ticket always wins, and does not spend a code sent with it:
        // reopening a used pairing link must not cost a working device its
        // access, and an unspent code stays available for another device.
        if let Some(ticket) = ticket {
            // A remembered ticket outlives the run that issued it, so it
            // only works from the origin it paired from.
            let remembered = self.remembers();
            let found = find(&self.tickets, &digest(ticket))
                .filter(|(_, existing)| !remembered || existing.origin == origin);
            if let Some((ticket_digest, existing)) = found {
                if existing
                    .expires_at
                    .is_none_or(|deadline| deadline > unix_now())
                {
                    return Some(Authentication {
                        ticket: None,
                        expires_at: existing.expires_at,
                        ticket_digest: *ticket_digest,
                        pairing: None,
                    });
                }
            }
        }
        let code = code?;
        let pairing = *find(&self.pairings, &digest(code))?.0;
        let pairing_expires_at = self.pairings.remove(&pairing)?;
        if pairing_expires_at <= unix_now() || self.tickets.len() >= self.max_devices {
            return None;
        }
        let ticket = random_token(32).ok()?;
        let expires_at = self
            .ticket_seconds
            .map(|seconds| unix_now().saturating_add(seconds));
        let ticket_digest = digest(&ticket);
        self.tickets.insert(
            ticket_digest,
            Ticket {
                expires_at,
                live: 0,
                idle_since: Some(unix_now()),
                origin: origin.to_string(),
                created_at: unix_now(),
            },
        );
        self.save();
        Some(Authentication {
            ticket: Some(ticket),
            expires_at,
            ticket_digest,
            pairing: Some((pairing, pairing_expires_at)),
        })
    }

    pub fn rollback(&mut self, authentication: Authentication) {
        let Some((pairing, expires_at)) = authentication.pairing else {
            return;
        };
        if let Some(ticket) = authentication.ticket {
            self.tickets.remove(&digest(&ticket));
            self.save();
        }
        if expires_at > unix_now() {
            self.pairings.insert(pairing, expires_at);
        }
    }

    pub fn create_pairing(&mut self) -> Option<BrowserPairing> {
        self.purge();
        if self.tickets.len() + self.pairings.len() >= self.max_devices {
            return None;
        }
        let code = random_token(24).ok()?;
        let expires_at = unix_now().saturating_add(PAIRING_SECONDS);
        self.pairings.insert(digest(&code), expires_at);
        Some(BrowserPairing { code, expires_at })
    }

    /// Create a pairing link on behalf of the operator at the terminal running
    /// the bridge. When the limit is full, exactly one slot is freed: the
    /// oldest unused pairing link, which the new link replaces, or else the
    /// device disconnected longest. That browser must pair again if it returns.
    /// Connected devices, and devices that disconnected too
    /// recently to tell apart from a reconnecting tab, are never revoked.
    pub fn create_operator_pairing(&mut self) -> Result<(BrowserPairing, Reclaimed), Full> {
        self.purge();
        let mut reclaimed = Reclaimed::Nothing;
        if self.tickets.len() + self.pairings.len() >= self.max_devices {
            let now = unix_now();
            let oldest_link = self
                .pairings
                .iter()
                .min_by_key(|(_, expires_at)| **expires_at)
                .map(|(pairing, _)| *pairing);
            let idle_device = self
                .tickets
                .iter()
                .filter(|(_, ticket)| ticket.live == 0)
                .filter_map(|(digest, ticket)| Some((digest, ticket.idle_since?)))
                .filter(|(_, since)| now.saturating_sub(*since) >= self.reconnect_grace)
                .min_by_key(|(_, since)| *since)
                .map(|(digest, _)| *digest);
            if let Some(pairing) = oldest_link {
                self.pairings.remove(&pairing);
                reclaimed = Reclaimed::UnusedLink;
            } else if let Some(digest) = idle_device {
                self.tickets.remove(&digest);
                self.save();
                reclaimed = Reclaimed::IdleDevice;
            }
        }
        match self.create_pairing() {
            Some(pairing) => Ok((pairing, reclaimed)),
            None => Err(Full {
                reconnecting: self.tickets.values().filter(|t| t.live == 0).count(),
            }),
        }
    }

    /// Record an open connection for a ticket. Pair with [`Self::disconnect`].
    /// Returns `false` if the ticket was revoked since it authenticated; the
    /// connection must then be closed.
    pub fn connect(&mut self, ticket_digest: &[u8; 32]) -> bool {
        if !self.is_valid(ticket_digest) {
            return false;
        }
        let Some(ticket) = self.tickets.get_mut(ticket_digest) else {
            return false;
        };
        ticket.live += 1;
        ticket.idle_since = None;
        true
    }

    pub fn disconnect(&mut self, ticket_digest: &[u8; 32]) {
        if let Some(ticket) = self.tickets.get_mut(ticket_digest) {
            ticket.live = ticket.live.saturating_sub(1);
            if ticket.live == 0 {
                ticket.idle_since = Some(unix_now());
            }
        }
    }

    pub fn is_valid(&self, ticket_digest: &[u8; 32]) -> bool {
        self.tickets.get(ticket_digest).is_some_and(|ticket| {
            ticket
                .expires_at
                .is_none_or(|deadline| deadline > unix_now())
        })
    }

    /// Forget only this authenticated browser, including all its open tabs.
    pub fn revoke(&mut self, ticket_digest: &[u8; 32]) {
        if self.tickets.remove(ticket_digest).is_some() {
            self.save();
        }
    }

    pub fn set_max_devices(&mut self, max_devices: usize) -> Result<(), LimitError> {
        self.purge();
        if max_devices > self.ceiling {
            return Err(LimitError::AboveCeiling);
        }
        if max_devices < self.tickets.len() + self.pairings.len() {
            return Err(LimitError::BelowUsed);
        }
        self.max_devices = max_devices;
        Ok(())
    }

    pub fn status(&mut self) -> BrowserDeviceStatus {
        self.purge();
        BrowserDeviceStatus {
            paired_devices: self.tickets.len(),
            pending_pairings: self.pairings.len(),
            max_devices: self.max_devices,
            limit_ceiling: self.ceiling,
        }
    }

    fn purge(&mut self) {
        self.purge_at(unix_now());
    }

    fn purge_at(&mut self, now: u64) {
        self.pairings.retain(|_, expires_at| *expires_at > now);
        let before = self.tickets.len();
        self.tickets
            .retain(|_, ticket| ticket.expires_at.is_none_or(|deadline| deadline > now));
        if self.tickets.len() != before {
            self.save();
        }
    }

    /// Add browsers saved by an earlier run and return how many were dropped.
    fn restore(
        &mut self,
        stored: Vec<StoredDevice>,
        origin_allowed: &dyn Fn(&str) -> bool,
        now: u64,
    ) -> usize {
        let total = stored.len();
        let mut kept: Vec<_> = stored
            .into_iter()
            .filter(|device| origin_allowed(&device.origin))
            .filter_map(|device| {
                let digest = digest_from_hex(&device.ticket_sha256)?;
                // A --ticket-ttl given now also bounds browsers paired before it.
                let ttl_deadline = self
                    .ticket_seconds
                    .map(|seconds| device.created_at.saturating_add(seconds));
                let expires_at = match (device.expires_at, ttl_deadline) {
                    (Some(saved), Some(ttl)) => Some(saved.min(ttl)),
                    (saved, ttl) => saved.or(ttl),
                };
                expires_at.is_none_or(|deadline| deadline > now).then(|| {
                    let ticket = Ticket {
                        expires_at,
                        live: 0,
                        idle_since: Some(device.last_used_at),
                        origin: device.origin,
                        created_at: device.created_at,
                    };
                    (digest, ticket)
                })
            })
            .collect();
        // Under a lower --max-devices, keep the browsers used most recently.
        kept.sort_by_key(|(_, ticket)| Reverse(ticket.idle_since));
        kept.truncate(self.max_devices);
        self.tickets.extend(kept);
        total - self.tickets.len()
    }

    /// Write the remembered browsers, if this bridge remembers them. Only a
    /// SHA-256 of each ticket reaches the disk, never the ticket.
    fn save(&self) {
        let Some(file) = &self.devices else {
            return;
        };
        let now = unix_now();
        file.save(
            self.tickets
                .iter()
                .map(|(digest, ticket)| StoredDevice {
                    ticket_sha256: digest.iter().map(|byte| format!("{byte:02x}")).collect(),
                    origin: ticket.origin.clone(),
                    created_at: ticket.created_at,
                    // `idle_since` is `None` exactly while the browser is connected.
                    last_used_at: ticket.idle_since.unwrap_or(now),
                    expires_at: ticket.expires_at,
                })
                .collect(),
        );
    }
}

impl Drop for BrowserAuthority {
    /// Record when each remembered browser was last connected.
    fn drop(&mut self) {
        self.save();
    }
}

/// The remembered-browsers file and the startup check of each saved origin.
pub(super) type Remembered<'a> = (DeviceFile, &'a dyn Fn(&str) -> bool);

/// A session's remembered-browsers file, locked for the bridge's lifetime so
/// a second bridge on the same session cannot write back a browser this one
/// forgot.
pub(super) struct DeviceFile {
    path: PathBuf,
    _lock: File,
}

impl DeviceFile {
    pub fn lock(path: PathBuf) -> Result<Self, String> {
        let lock_path = path.with_extension("lock");
        let mut options = OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let lock = options
            .open(&lock_path)
            .map_err(|error| format!("cannot open {}: {error}", lock_path.display()))?;
        // A restarting bridge, or a just-forked child that has not exec'd yet, can hold
        // the lock for a moment after the previous owner let go: wait briefly first.
        let deadline = std::time::Instant::now() + LOCK_WAIT;
        while lock.try_lock_exclusive().is_err() {
            if std::time::Instant::now() >= deadline {
                return Err(
                    "another luvus web already remembers browsers for this session".to_string(),
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        Ok(Self { path, _lock: lock })
    }

    /// The saved browsers, or none when the file is missing or cannot be
    /// trusted. A broken file never stops the bridge: it starts empty.
    fn load(&self) -> Vec<StoredDevice> {
        read_devices(&self.path).unwrap_or_else(|reason| {
            eprintln!(
                "Luvus Web: ignoring remembered browsers in {}: {reason}. Those browsers must pair again.",
                self.path.display()
            );
            Vec::new()
        })
    }

    fn save(&self, devices: Vec<StoredDevice>) {
        let list = DeviceList {
            version: DEVICE_FILE_VERSION,
            devices,
        };
        let result = serde_json::to_vec_pretty(&list)
            .map_err(std::io::Error::other)
            .and_then(|bytes| crate::persist::write_private_file(&self.path, &bytes));
        if let Err(error) = result {
            // Fail closed: an outdated file could bring back a forgotten browser.
            let _ = std::fs::remove_file(&self.path);
            eprintln!(
                "Luvus Web: could not save remembered browsers to {}: {error}. \
                 Until a later save succeeds, a restart forgets every browser.",
                self.path.display()
            );
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DeviceList {
    version: u32,
    devices: Vec<StoredDevice>,
}

/// One remembered browser on disk.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredDevice {
    ticket_sha256: String,
    origin: String,
    created_at: u64,
    last_used_at: u64,
    expires_at: Option<u64>,
}

fn read_devices(path: &Path) -> Result<Vec<StoredDevice>, String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Never follow a link planted in place of the file.
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.to_string()),
    };
    // Checked on the open handle, so the file cannot be swapped in between.
    let metadata = file.metadata().map_err(|error| error.to_string())?;
    if !metadata.is_file() {
        return Err("it is not a regular file".to_string());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` has no preconditions.
        let owner = unsafe { libc::geteuid() };
        if metadata.uid() != owner || metadata.mode() & 0o077 != 0 {
            return Err("it must belong to you and be private to you (mode 0600)".to_string());
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_DEVICE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_DEVICE_FILE_BYTES {
        return Err("it is too large".to_string());
    }
    let list: DeviceList = serde_json::from_slice(&bytes)
        .map_err(|_| "it is not a valid remembered-browsers file".to_string())?;
    if list.version != DEVICE_FILE_VERSION {
        return Err(format!("format version {} is not supported", list.version));
    }
    Ok(list.devices)
}

/// Look `digest` up comparing it with every key in constant time, so timing
/// never tells how much of a guess matched.
fn find<'a, V>(map: &'a HashMap<[u8; 32], V>, digest: &[u8; 32]) -> Option<(&'a [u8; 32], &'a V)> {
    map.iter().fold(None, |found, entry| {
        if crate::uhp::constant_time_eq(entry.0, digest) {
            Some(entry)
        } else {
            found
        }
    })
}

fn digest_from_hex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() {
        return None;
    }
    let mut digest = [0_u8; 32];
    for (byte, pair) in digest.iter_mut().zip(text.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(digest)
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn random_token(bytes: usize) -> Result<String, getrandom::Error> {
    let mut random = vec![0_u8; bytes];
    fill(&mut random)?;
    Ok(base64_url(&random))
}

fn base64_url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(third & 0x3f) as usize] as char);
        }
    }
    output
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const LOCAL: &str = "http://127.0.0.1:4174";

    fn fresh(
        ticket_seconds: Option<u64>,
        max_devices: usize,
    ) -> (BrowserAuthority, BrowserPairing) {
        let (authority, initial) =
            BrowserAuthority::new(ticket_seconds, max_devices, None).unwrap();
        (authority, initial.unwrap())
    }

    fn redeem(authority: &mut BrowserAuthority, code: &str, origin: &str) -> String {
        let paired = authority.authenticate(Some(code), None, origin).unwrap();
        paired.ticket.clone().unwrap()
    }

    fn hex(digest: &[u8; 32]) -> String {
        digest.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    fn any_origin(_: &str) -> bool {
        true
    }

    /// A private directory for one test's remembered-browsers file.
    struct DeviceDir(PathBuf);

    impl DeviceDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("luvus-web-devices-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("web-devices.json")
        }

        /// Start a remembering bridge on this file.
        fn open(
            &self,
            ticket_seconds: Option<u64>,
            max_devices: usize,
            origin_allowed: &dyn Fn(&str) -> bool,
        ) -> (BrowserAuthority, Option<BrowserPairing>) {
            let file = DeviceFile::lock(self.file()).unwrap();
            BrowserAuthority::new(ticket_seconds, max_devices, Some((file, origin_allowed)))
                .unwrap()
        }

        /// Write remembered browsers whose tickets are the given names.
        fn write(&self, devices: &[(&str, u64, Option<u64>)]) {
            let devices: Vec<_> = devices
                .iter()
                .map(|(ticket, used, expires_at)| {
                    json!({
                        "ticket_sha256": hex(&digest(ticket)),
                        "origin": LOCAL,
                        "created_at": used,
                        "last_used_at": used,
                        "expires_at": expires_at,
                    })
                })
                .collect();
            let text = json!({"version": DEVICE_FILE_VERSION, "devices": devices}).to_string();
            crate::persist::write_private_file(&self.file(), text.as_bytes()).unwrap();
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.file()).unwrap()
        }
    }

    impl Drop for DeviceDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn tickets_are_found_by_hash_in_constant_time() {
        let mut tickets = HashMap::new();
        tickets.insert(digest("ticket-a"), 1);
        tickets.insert(digest("ticket-b"), 2);
        assert_eq!(
            find(&tickets, &digest("ticket-b")).map(|(_, v)| *v),
            Some(2)
        );
        assert!(find(&tickets, &digest("ticket-c")).is_none());

        let saved = hex(&digest("ticket-a"));
        assert_eq!(digest_from_hex(&saved), Some(digest("ticket-a")));
        let short = &saved[..62];
        for bad in [
            String::new(),
            short.to_string(),
            format!("{short}zz"),
            format!("{saved}00"),
        ] {
            assert!(digest_from_hex(&bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_remembered_browser_survives_a_bridge_restart() {
        let dir = DeviceDir::new("restart");
        let (mut authority, initial) = dir.open(None, 2, &any_origin);
        let device = authority
            .authenticate(Some(&initial.unwrap().code), None, LOCAL)
            .unwrap();
        let ticket = device.ticket.clone().unwrap();
        assert!(authority.connect(&device.ticket_digest));
        drop(authority); // the bridge stops

        let text = dir.text();
        assert!(!text.contains(&ticket), "the ticket never reaches the disk");
        assert!(text.contains(&hex(&device.ticket_digest)) && text.contains(LOCAL));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.file()).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let (mut restarted, initial) = dir.open(None, 2, &any_origin);
        assert!(initial.is_some(), "one slot is still free");
        let again = restarted
            .authenticate(None, Some(&ticket), LOCAL)
            .expect("the old ticket still works");
        assert!(again.ticket.is_none(), "no new ticket is issued");
        assert_eq!(again.expires_at, None);
        assert_eq!(restarted.status().paired_devices, 1);
    }

    #[test]
    fn a_remembered_ticket_only_works_from_the_allowed_origin_it_paired_from() {
        let dir = DeviceDir::new("origin");
        let (mut authority, initial) = dir.open(None, 2, &any_origin);
        let ticket = redeem(&mut authority, &initial.unwrap().code, LOCAL);
        assert!(authority
            .authenticate(None, Some(&ticket), "https://other.example")
            .is_none());
        assert!(authority.authenticate(None, Some(&ticket), LOCAL).is_some());
        drop(authority);

        // Restarted without that origin, the browser is forgotten for good.
        let (mut restarted, _) = dir.open(None, 2, &|origin: &str| origin != LOCAL);
        assert!(restarted.authenticate(None, Some(&ticket), LOCAL).is_none());
        drop(restarted);
        let (mut back, _) = dir.open(None, 2, &any_origin);
        assert!(back.authenticate(None, Some(&ticket), LOCAL).is_none());

        // Unchanged without --remember-devices.
        let (mut memory, initial) = fresh(None, 1);
        let ticket = redeem(&mut memory, &initial.code, LOCAL);
        assert!(memory
            .authenticate(None, Some(&ticket), "https://other.example")
            .is_some());
    }

    #[test]
    fn forgetting_a_remembered_browser_lasts_across_restarts() {
        let dir = DeviceDir::new("forget");
        let (mut authority, initial) = dir.open(None, 2, &any_origin);
        let laptop = authority
            .authenticate(Some(&initial.unwrap().code), None, LOCAL)
            .unwrap();
        let link = authority.create_pairing().unwrap();
        let phone = redeem(&mut authority, &link.code, LOCAL);
        authority.revoke(&laptop.ticket_digest);
        assert!(
            !dir.text().contains(&hex(&laptop.ticket_digest)),
            "saved as soon as it is forgotten"
        );
        drop(authority);

        let (mut restarted, _) = dir.open(None, 2, &any_origin);
        assert!(restarted
            .authenticate(None, laptop.ticket.as_deref(), LOCAL)
            .is_none());
        assert!(restarted.authenticate(None, Some(&phone), LOCAL).is_some());
    }

    #[test]
    fn expired_remembered_browsers_are_purged_on_load() {
        let dir = DeviceDir::new("ttl");
        let now = unix_now();
        dir.write(&[
            ("expired", now - 100, Some(now - 1)),
            ("finite", now - 100, Some(now + 100)),
            ("forever", now - 100, None),
        ]);
        let (mut authority, _) = dir.open(None, 4, &any_origin);
        assert!(authority
            .authenticate(None, Some("expired"), LOCAL)
            .is_none());
        assert!(authority
            .authenticate(None, Some("finite"), LOCAL)
            .is_some());
        assert!(authority
            .authenticate(None, Some("forever"), LOCAL)
            .is_some());
        assert!(
            !dir.text().contains(&hex(&digest("expired"))),
            "purged from disk"
        );
        drop(authority);

        // A --ticket-ttl given now also bounds browsers paired before it.
        let (mut bounded, _) = dir.open(Some(150), 4, &any_origin);
        let forever = bounded.authenticate(None, Some("forever"), LOCAL).unwrap();
        assert_eq!(forever.expires_at, Some(now + 50));
        drop(bounded);
        let (mut shorter, _) = dir.open(Some(50), 4, &any_origin);
        assert!(shorter.authenticate(None, Some("forever"), LOCAL).is_none());
        assert!(shorter.authenticate(None, Some("finite"), LOCAL).is_none());
    }

    #[test]
    fn a_lower_device_limit_keeps_the_most_recently_used_browsers() {
        let dir = DeviceDir::new("limit");
        let now = unix_now();
        dir.write(&[
            ("oldest", now - 300, None),
            ("older", now - 200, None),
            ("recent", now - 100, None),
        ]);
        let (mut authority, initial) = dir.open(None, 2, &any_origin);
        assert!(initial.is_none(), "remembered browsers take both slots");
        assert!(authority
            .authenticate(None, Some("oldest"), LOCAL)
            .is_none());
        assert!(authority
            .authenticate(None, Some("recent"), LOCAL)
            .is_some());
        assert!(authority.create_pairing().is_none());
        // The operator can still free the slot idle longest for a new link.
        let (_, reclaimed) = authority.create_operator_pairing().unwrap();
        assert_eq!(reclaimed, Reclaimed::IdleDevice);
        assert!(authority.authenticate(None, Some("older"), LOCAL).is_none());
        drop(authority);

        let (mut wider, initial) = dir.open(None, 3, &any_origin);
        assert!(initial.is_some());
        assert_eq!(wider.status().paired_devices, 1, "both removals were saved");
        assert!(wider.authenticate(None, Some("recent"), LOCAL).is_some());
    }

    #[test]
    fn an_untrustworthy_file_is_ignored_without_failing() {
        let dir = DeviceDir::new("corrupt");
        crate::persist::write_private_file(&dir.file(), b"{not json").unwrap();
        let (mut authority, initial) = dir.open(None, 1, &any_origin);
        assert!(initial.is_some());
        assert_eq!(authority.status().paired_devices, 0);
        drop(authority);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // A valid file that others may read is not trusted either.
            dir.write(&[("exposed", unix_now(), None)]);
            std::fs::set_permissions(dir.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
            let (mut authority, _) = dir.open(None, 2, &any_origin);
            assert!(authority
                .authenticate(None, Some("exposed"), LOCAL)
                .is_none());
            drop(authority);

            // Nor is a link planted in its place.
            dir.write(&[("linked", unix_now(), None)]);
            let elsewhere = dir.0.join("elsewhere.json");
            std::fs::rename(dir.file(), &elsewhere).unwrap();
            std::os::unix::fs::symlink(&elsewhere, dir.file()).unwrap();
            let (mut authority, _) = dir.open(None, 2, &any_origin);
            assert!(authority
                .authenticate(None, Some("linked"), LOCAL)
                .is_none());
        }
    }

    #[test]
    fn only_one_bridge_remembers_browsers_for_a_session() {
        let dir = DeviceDir::new("lock");
        let first = DeviceFile::lock(dir.file()).unwrap();
        assert!(DeviceFile::lock(dir.file()).is_err());
        drop(first);
        assert!(DeviceFile::lock(dir.file()).is_ok());
    }

    #[test]
    fn without_remembering_nothing_is_written() {
        let _env = crate::persist::test_env("web-no-remember");
        let (mut authority, initial) = fresh(None, 2);
        let device = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.revoke(&device.ticket_digest);
        drop(authority);
        assert!(
            !crate::persist::config_dir().exists(),
            "no state was created"
        );
    }

    #[test]
    fn process_bound_ticket_survives_time_and_browser_disconnects() {
        let (mut authority, initial) = fresh(None, 1);
        let browser = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        assert_eq!(browser.expires_at, None);
        authority.purge_at(unix_now() + 7 * 24 * 60 * 60);
        for _ in 0..2 {
            assert!(authority.connect(&browser.ticket_digest));
        }
        authority.disconnect(&browser.ticket_digest);
        assert_eq!(authority.tickets[&browser.ticket_digest].live, 1);
        assert!(authority.create_operator_pairing().is_err());
        authority.disconnect(&browser.ticket_digest);
        assert!(authority
            .authenticate(None, browser.ticket.as_deref(), LOCAL)
            .is_some());
        assert_eq!(authority.status().paired_devices, 1);
    }

    #[test]
    fn finite_tickets_expire_without_extending_on_reconnect() {
        let (mut authority, initial) = fresh(Some(600), 1);
        let browser = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        let again = authority
            .authenticate(None, browser.ticket.as_deref(), LOCAL)
            .unwrap();
        assert_eq!(again.expires_at, browser.expires_at);
        authority.purge_at(browser.expires_at.unwrap());
        assert!(!authority.is_valid(&browser.ticket_digest));
        assert!(!authority.connect(&browser.ticket_digest));
        assert!(authority
            .authenticate(None, browser.ticket.as_deref(), LOCAL)
            .is_none());
    }

    #[test]
    fn forgetting_a_browser_revokes_its_ticket_not_other_devices() {
        let (mut authority, initial) = fresh(None, 2);
        let browser = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        let link = authority.create_pairing().unwrap();
        let phone = authority
            .authenticate(Some(&link.code), None, LOCAL)
            .unwrap();
        authority.revoke(&browser.ticket_digest);
        assert!(!authority.is_valid(&browser.ticket_digest));
        assert!(authority
            .authenticate(None, browser.ticket.as_deref(), LOCAL)
            .is_none());
        assert!(authority.is_valid(&phone.ticket_digest));
        assert!(authority
            .authenticate(None, phone.ticket.as_deref(), LOCAL)
            .is_some());
        assert_eq!(authority.status().paired_devices, 1);
        let (mut restarted, _) = fresh(None, 2);
        assert!(restarted
            .authenticate(None, phone.ticket.as_deref(), LOCAL)
            .is_none());
    }

    #[test]
    fn pairing_is_one_use_and_tickets_are_independent() {
        let (mut authority, initial) = fresh(Some(600), 2);
        let desktop = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        assert!(authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .is_none());
        assert!(authority
            .authenticate(None, desktop.ticket.as_deref(), LOCAL)
            .is_some());

        let phone = authority.create_pairing().unwrap();
        let phone = authority
            .authenticate(Some(&phone.code), None, LOCAL)
            .unwrap();
        assert_ne!(desktop.ticket, phone.ticket);
        assert_eq!(
            authority.status(),
            BrowserDeviceStatus {
                paired_devices: 2,
                pending_pairings: 0,
                max_devices: 2,
                limit_ceiling: 2,
            }
        );
        assert!(authority.create_pairing().is_none());
        assert_eq!(authority.set_max_devices(1), Err(LimitError::BelowUsed));
    }

    #[test]
    fn a_valid_ticket_wins_without_spending_a_code_sent_with_it() {
        let (mut authority, initial) = fresh(Some(600), 2);
        let device = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        let spare = authority.create_pairing().unwrap();

        // Reopening a spent link from a tab that still holds its ticket.
        let again = authority
            .authenticate(Some(&initial.code), device.ticket.as_deref(), LOCAL)
            .expect("the ticket still authenticates");
        assert!(again.ticket.is_none(), "no new ticket is issued");
        assert_eq!(again.ticket_digest, device.ticket_digest);

        // A valid ticket sent with an unspent code leaves that code unspent.
        authority
            .authenticate(Some(&spare.code), device.ticket.as_deref(), LOCAL)
            .unwrap();
        assert!(authority
            .authenticate(Some(&spare.code), None, LOCAL)
            .is_some());
    }

    #[test]
    fn a_browser_may_lower_but_never_raise_the_operator_limit() {
        let (mut authority, _) = fresh(Some(600), 3);
        assert_eq!(authority.set_max_devices(4), Err(LimitError::AboveCeiling));
        assert_eq!(authority.set_max_devices(8), Err(LimitError::AboveCeiling));
        assert_eq!(authority.set_max_devices(2), Ok(()));
        assert_eq!(
            authority.set_max_devices(3),
            Ok(()),
            "back up to the ceiling"
        );
        assert_eq!(authority.status().limit_ceiling, 3);
    }

    #[test]
    fn operator_pairing_replaces_the_oldest_unused_link_first() {
        // Default limit: the initial link plus one more fill both slots.
        let (mut authority, initial) = fresh(Some(600), 2);
        let (second, reclaimed) = authority.create_operator_pairing().unwrap();
        assert_eq!(reclaimed, Reclaimed::Nothing);
        let now = unix_now();
        authority.pairings.insert(digest(&initial.code), now + 100); // oldest
        authority.pairings.insert(digest(&second.code), now + 200);

        let (third, reclaimed) = authority.create_operator_pairing().unwrap();
        assert_eq!(reclaimed, Reclaimed::UnusedLink);
        assert!(authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .is_none());
        assert!(authority
            .authenticate(Some(&second.code), None, LOCAL)
            .is_some());
        assert_eq!(authority.status().pending_pairings, 1);
        assert!(authority
            .authenticate(Some(&third.code), None, LOCAL)
            .is_some());
    }

    #[test]
    fn operator_pairing_reclaims_one_long_disconnected_device() {
        let (mut authority, initial) = fresh(Some(600), 3);
        authority.reconnect_grace = 0;
        let open = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.connect(&open.ticket_digest);
        let mut closed = Vec::new();
        for since in [20, 10] {
            let link = authority.create_pairing().unwrap();
            let device = authority
                .authenticate(Some(&link.code), None, LOCAL)
                .unwrap();
            authority.connect(&device.ticket_digest);
            authority.disconnect(&device.ticket_digest); // its tab was closed
            authority
                .tickets
                .get_mut(&device.ticket_digest)
                .unwrap()
                .idle_since = Some(since);
            closed.push(device);
        }
        assert!(authority.create_pairing().is_none(), "the limit is full");

        let (_, reclaimed) = authority.create_operator_pairing().unwrap();
        assert_eq!(reclaimed, Reclaimed::IdleDevice);
        let still = |authority: &mut BrowserAuthority, device: &Authentication| {
            authority
                .authenticate(None, device.ticket.as_deref(), LOCAL)
                .is_some()
        };
        assert!(!still(&mut authority, &closed[1]), "disconnected longest");
        assert!(still(&mut authority, &closed[0]), "only one slot is freed");
        assert!(still(&mut authority, &open), "connected devices stay");
    }

    #[test]
    fn operator_pairing_spares_a_tab_that_may_be_reconnecting() {
        let (mut authority, initial) = fresh(Some(600), 1);
        let tab = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.connect(&tab.ticket_digest);
        authority.disconnect(&tab.ticket_digest); // waiting to reconnect

        assert_eq!(
            authority.create_operator_pairing().unwrap_err(),
            Full { reconnecting: 1 }
        );
        assert!(authority
            .authenticate(None, tab.ticket.as_deref(), LOCAL)
            .is_some());
    }

    #[test]
    fn operator_pairing_spares_a_device_between_pairing_and_connecting() {
        let (mut authority, initial) = fresh(Some(600), 1);
        let tab = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        assert!(authority.create_operator_pairing().is_err());
        assert!(authority
            .authenticate(None, tab.ticket.as_deref(), LOCAL)
            .is_some());
    }

    #[test]
    fn a_ticket_reclaimed_after_authenticating_cannot_connect() {
        let (mut authority, initial) = fresh(Some(600), 1);
        authority.reconnect_grace = 0;
        let device = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.connect(&device.ticket_digest);
        authority.disconnect(&device.ticket_digest);

        // The tab reconnects and authenticates, then the operator presses
        // Enter before its socket registers the connection.
        let again = authority
            .authenticate(None, device.ticket.as_deref(), LOCAL)
            .unwrap();
        let (_, reclaimed) = authority.create_operator_pairing().unwrap();
        assert_eq!(reclaimed, Reclaimed::IdleDevice);
        assert!(!authority.connect(&again.ticket_digest), "must be closed");
    }

    #[test]
    fn operator_pairing_never_revokes_a_connected_device() {
        let (mut authority, initial) = fresh(Some(600), 1);
        authority.reconnect_grace = 0;
        let open = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.connect(&open.ticket_digest);

        assert_eq!(
            authority.create_operator_pairing().unwrap_err(),
            Full { reconnecting: 0 }
        );
        assert!(authority
            .authenticate(None, open.ticket.as_deref(), LOCAL)
            .is_some());
    }

    #[test]
    fn url_tokens_use_only_unreserved_characters() {
        for length in 1..=64 {
            let token = random_token(length).unwrap();
            assert!(token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')));
        }
    }

    #[test]
    fn rolled_back_pairing_can_authenticate_again() {
        let (mut authority, initial) = fresh(Some(600), 1);
        let authentication = authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .unwrap();
        authority.rollback(authentication);

        assert_eq!(authority.status().pending_pairings, 1);
        assert!(authority
            .authenticate(Some(&initial.code), None, LOCAL)
            .is_some());
    }
}
