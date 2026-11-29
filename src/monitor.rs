//! Background network monitor: pings each target on an interval, self-heals
//! target IPs by MAC via the ARP table, and appends results to shared history.
//! Runs on a worker thread; the UI only reads the shared state.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::net::Ipv4Addr;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows::netioapi::{FreeMibTable, GetIpNetTable2, MIB_IPNET_ROW2, MIB_IPNET_TABLE2};
use windows::nldef::{
    NlnsDelay, NlnsPermanent, NlnsProbe, NlnsReachable, NlnsStale, NlnsUnreachable,
};
use windows::winerror::{ERROR_NOT_FOUND, NO_ERROR};
use windows::ws2::{ADDRESS_FAMILY, AF_INET};

use crate::bandwidth::BandwidthHistory;
use crate::config::{self, Config, Target};
use crate::history::{History, Sample};
use crate::icmp::{self, EchoClient};
use crate::notification;

/// Intervals auto mode walks between, fastest first. Idle sits on the last
/// rung; a drop snaps straight back to the first.
pub const AUTO_LADDER: [u32; 4] = [1_000, 2_000, 5_000, 10_000];

/// Consecutive loss-free rounds needed before auto mode steps one rung slower.
pub const AUTO_BACKOFF_RUN: u32 = 10;

/// Floor on the gap between two consecutive pings, so a long target list can't
/// turn into a burst.
const MIN_PING_GAP_MS: u32 = 50;

/// Auto-interval state machine. Any drop on any target drops us to the fastest
/// rung immediately; recovery is gradual, one rung per clean round-robin run,
/// so a flapping link keeps sampling fast instead of oscillating.
pub struct AutoInterval {
    step: usize,
    clean_run: u32,
}

impl Default for AutoInterval {
    fn default() -> Self {
        Self {
            step: AUTO_LADDER.len() - 1,
            clean_run: 0,
        }
    }
}

impl AutoInterval {
    /// The interval each target is currently pinged at.
    pub fn interval_ms(&self) -> u32 {
        AUTO_LADDER[self.step]
    }

    /// A packet was dropped: snap to the fastest rung right away.
    pub fn on_loss(&mut self) {
        self.step = 0;
        self.clean_run = 0;
    }

    /// One full pass over every target completed with no drops.
    pub fn on_clean_round(&mut self) {
        self.clean_run += 1;
        if self.clean_run >= AUTO_BACKOFF_RUN {
            self.clean_run = 0;
            self.step = (self.step + 1).min(AUTO_LADDER.len() - 1);
        }
    }

    /// Clean rounds still needed before the next step down in speed, or `None`
    /// once we're already at the slowest rung.
    pub fn clean_needed(&self) -> Option<u32> {
        (self.step + 1 < AUTO_LADDER.len()).then(|| AUTO_BACKOFF_RUN - self.clean_run)
    }
}

/// State shared between the worker thread and the UI thread.
pub struct AppState {
    pub history: History,
    /// Interface throughput, sampled independently of the pings.
    pub bandwidth: BandwidthHistory,
    /// Whether the monitor picks its own interval (see [`AutoInterval`]).
    pub auto_interval: bool,
    /// The manual interval, used when `auto_interval` is off.
    pub interval_ms: u32,
    /// The interval actually in force right now. Equals `interval_ms` unless
    /// auto mode has sped things up.
    pub current_interval_ms: u32,
    /// In auto mode, how many more clean samples are needed before slowing down
    /// a rung. `None` when already at the slowest rung (or auto is off).
    pub auto_clean_needed: Option<u32>,
    pub window_mins: i64,
    pub stacked_bandwidth: bool,
    pub packet_loss_alert_threshold: u32,
    pub targets: Vec<Target>,
    /// Bumped whenever a new sample lands, so the UI can cheaply detect changes.
    pub revision: u64,
}

pub type Shared = Arc<Mutex<AppState>>;

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Build the shared state. History starts empty each launch — stale samples
/// from a previous run would otherwise show up as bogus packet loss (their
/// target names no longer match the current config). The old file is removed.
pub fn init_shared(cfg: &Config) -> Shared {
    let _ = std::fs::remove_file(config::history_path());
    Arc::new(Mutex::new(AppState {
        history: History::default(),
        bandwidth: BandwidthHistory::default(),
        auto_interval: cfg.auto_interval,
        interval_ms: cfg.interval_ms,
        current_interval_ms: if cfg.auto_interval {
            AUTO_LADDER[AUTO_LADDER.len() - 1]
        } else {
            cfg.interval_ms
        },
        auto_clean_needed: None,
        window_mins: cfg.window_mins,
        stacked_bandwidth: cfg.stacked_bandwidth,
        packet_loss_alert_threshold: cfg.packet_loss_alert_threshold,
        targets: cfg.targets.clone(),
        revision: 0,
    }))
}

/// Wipe all collected history in place (used by the settings "Clear data"
/// button). Bumps the revision so the UI redraws.
pub fn clear_history(shared: &Shared) {
    {
        let mut st = shared.lock().unwrap();
        st.history.samples.clear();
        st.bandwidth.samples.clear();
        st.revision = st.revision.wrapping_add(1);
    }
    let _ = std::fs::remove_file(config::history_path());
}

/// Spawn the monitor worker. It runs for the lifetime of the process.
pub fn spawn(shared: Shared, cfg: Config) {
    thread::spawn(move || worker(shared, cfg));
}

fn worker(shared: Shared, cfg: Config) {
    if let Err(e) = unsafe { windows::ro::RoInitialize(windows::ro::RO_INIT_MULTITHREADED) }.ok() {
        eprintln!("failed to initialize Windows Runtime on monitor thread: {e}");
    }

    // `None` means "never resolved yet", so the first loop iteration resolves
    // immediately. Avoids `Instant - Duration`, which panics on short uptimes.
    let mut last_resolve: Option<Instant> = None;
    let mut last_save = Instant::now();
    let mut alerted_targets = HashSet::new();
    let mut auto = AutoInterval::default();
    // Round-robin cursor and whether the current pass has seen any drop.
    let mut next_target = 0usize;
    let mut round_had_loss = false;
    let mut echo_client = None;

    loop {
        // Snapshot the mutable bits under the lock, then release it for the
        // slow ping/neighbor work.
        let (mut targets, interval_ms, auto_enabled) = {
            let st = shared.lock().unwrap();
            (st.targets.clone(), st.interval_ms, st.auto_interval)
        };

        if last_resolve.is_none_or(|t| t.elapsed() >= Duration::from_millis(cfg.mac_resolve_ms)) {
            resolve_macs(&mut targets, cfg.timeout_ms);
            last_resolve = Some(Instant::now());
            // Push any healed IPs back into shared state (matched by name).
            let mut st = shared.lock().unwrap();
            for t in &targets {
                if let Some(cur) = st.targets.iter_mut().find(|x| x.name == t.name) {
                    cur.ip = t.ip.clone();
                }
            }
        }

        if targets.is_empty() {
            next_target = 0;
            round_had_loss = false;
            thread::sleep(Duration::from_millis(interval_ms as u64));
            continue;
        }

        // Ping one target per iteration so the load is spread evenly across the
        // interval instead of arriving in a burst. The target list can change
        // between iterations, so wrap the cursor defensively.
        next_target %= targets.len();
        let target = &targets[next_target];
        let started = Instant::now();
        let latency = ping(&mut echo_client, &target.ip, cfg.timeout_ms);
        let sample = Sample {
            t: now_ms(),
            v: std::iter::once((target.name.clone(), latency)).collect(),
        };

        // Auto mode reacts to a drop immediately, but only slows back down on a
        // full clean pass over every target.
        if latency.is_none() {
            round_had_loss = true;
            auto.on_loss();
        }
        next_target += 1;
        if next_target >= targets.len() {
            next_target = 0;
            if !round_had_loss {
                auto.on_clean_round();
            }
            round_had_loss = false;
        }

        let round_ms = if auto_enabled {
            auto.interval_ms()
        } else {
            auto = AutoInterval::default();
            interval_ms
        };
        let alerts = {
            let mut st = shared.lock().unwrap();
            st.current_interval_ms = round_ms;
            st.auto_clean_needed = auto_enabled.then(|| auto.clean_needed()).flatten();
            st.history.push(sample);
            st.history
                .prune(now_ms(), cfg.history_max_age_ms, cfg.history_max_samples);
            st.revision = st.revision.wrapping_add(1);
            evaluate_alerts(
                &st.history,
                &st.targets,
                st.window_mins,
                st.packet_loss_alert_threshold,
                &mut alerted_targets,
                now_ms(),
            )
        };
        if !alerts.is_empty()
            && let Err(e) = notification::show_packet_loss_alert(&alerts)
        {
            eprintln!("failed to show packet-loss notification: {e}");
        }
        // Debounced persistence (~every 2s).
        if last_save.elapsed() >= Duration::from_secs(2) {
            let st = shared.lock().unwrap();
            st.history.save(&config::history_path());
            drop(st);
            last_save = Instant::now();
        }

        // Space the pings evenly: each target still gets one ping per
        // `round_ms`, but consecutive pings are a fraction of that apart.
        // Time already spent waiting on this ping counts toward the gap.
        let gap =
            Duration::from_millis((round_ms / targets.len() as u32).max(MIN_PING_GAP_MS) as u64);
        thread::sleep(gap.saturating_sub(started.elapsed()));
    }
}

/// Cap on the time credit (ms) a single sample can earn, so one long gap — the
/// app was asleep, or a target was just added — can't swamp the window.
const MAX_SAMPLE_WEIGHT_MS: i64 = 60_000;

/// Credit given to a sample with no predecessor to measure a gap against.
const DEFAULT_SAMPLE_WEIGHT_MS: i64 = 1_000;

/// Packet loss for one target over the window ending now, as
/// `(samples measured, loss %)`.
///
/// Loss is weighted by the time each sample stands for (the gap since the
/// previous sample) rather than by raw sample count. With a variable interval
/// that matters: an outage sampled at 1 s would otherwise contribute ten times
/// as many samples per second as the healthy 10 s stretches around it and
/// wildly overstate the loss.
pub fn target_loss(history: &History, target_name: &str, cutoff: i64) -> (usize, u32) {
    let mut measured = 0usize;
    let mut total_weight = 0i64;
    let mut dropped_weight = 0i64;

    for (i, sample) in history.samples.iter().enumerate() {
        if sample.t < cutoff {
            continue;
        }
        let Some(latency) = sample.v.get(target_name) else {
            continue;
        };
        measured += 1;
        let weight = i
            .checked_sub(1)
            .and_then(|prev| history.samples.get(prev))
            .map(|prev| sample.t - prev.t)
            .unwrap_or(DEFAULT_SAMPLE_WEIGHT_MS)
            .clamp(1, MAX_SAMPLE_WEIGHT_MS);
        total_weight += weight;
        if latency.is_none() {
            dropped_weight += weight;
        }
    }

    let loss = if total_weight > 0 {
        (dropped_weight * 100 / total_weight) as u32
    } else {
        0
    };
    (measured, loss)
}

fn evaluate_alerts(
    history: &History,
    targets: &[Target],
    window_mins: i64,
    threshold: u32,
    alerted_targets: &mut HashSet<String>,
    now: i64,
) -> Vec<(String, u32)> {
    let current_names: HashSet<&str> = targets.iter().map(|target| target.name.as_str()).collect();
    alerted_targets.retain(|name| current_names.contains(name.as_str()));

    let cutoff = now - window_mins * 60_000;
    let mut newly_alerting = Vec::new();
    for target in targets {
        let (measured, loss) = target_loss(history, &target.name, cutoff);
        let above = measured >= 10 && loss > threshold;
        if above {
            if alerted_targets.insert(target.name.clone()) {
                newly_alerting.push((target.name.clone(), loss));
            }
        } else {
            alerted_targets.remove(&target.name);
        }
    }
    newly_alerting
}

/// Ping one host once. Returns the latency in ms, or `None` on drop/timeout.
fn ping(client: &mut Option<EchoClient>, ip: &str, timeout_ms: u32) -> Option<u32> {
    let result = (|| {
        if client.is_none() {
            *client = Some(EchoClient::new()?);
        }
        client.as_mut().unwrap().ping_host(ip, timeout_ms)
    })();
    match result {
        Ok(latency) => latency,
        Err(error) => {
            eprintln!("failed to ping {ip}: {error}");
            None
        }
    }
}

fn norm_mac(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_hexdigit())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Format a MAC as canonical uppercase dash-separated pairs (e.g. `0C-EF-15-...`).
fn fmt_mac(mac: &[u8; 6]) -> String {
    mac.iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

// Field order defines snapshot-local preference, not a routing decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Neighbor {
    unreachable: bool,
    interface_index: u32,
    ip: Ipv4Addr,
    mac: [u8; 6],
}

struct NeighborTable {
    pointer: NonNull<MIB_IPNET_TABLE2>,
    free: unsafe fn(*const c_void),
}

impl Drop for NeighborTable {
    fn drop(&mut self) {
        unsafe { (self.free)(self.pointer.as_ptr().cast()) };
    }
}

fn read_neighbors() -> Result<Vec<Neighbor>, String> {
    let mut table = std::ptr::null_mut();
    let status = unsafe { GetIpNetTable2(ADDRESS_FAMILY(AF_INET as u16), &mut table) };
    // This API reports Win32 error codes despite the pinned NTSTATUS wrapper.
    unsafe { neighbors_from_native_result(status.0 as u32, table, FreeMibTable) }
}

/// On success or ERROR_NOT_FOUND, any non-null table must be an owned native
/// allocation with NumEntries valid rows, releasable by `free`.
unsafe fn neighbors_from_native_result(
    status: u32,
    table: *mut MIB_IPNET_TABLE2,
    free: unsafe fn(*const c_void),
) -> Result<Vec<Neighbor>, String> {
    if status != NO_ERROR && status != ERROR_NOT_FOUND {
        return Err(format!("GetIpNetTable2 failed with error {status}"));
    }
    let owner = NonNull::new(table).map(|pointer| NeighborTable { pointer, free });
    if status == ERROR_NOT_FOUND {
        return Ok(Vec::new());
    }
    let owner =
        owner.ok_or_else(|| "GetIpNetTable2 returned a null table on success".to_string())?;
    let pointer = owner.pointer.as_ptr();
    let count = unsafe { std::ptr::addr_of!((*pointer).NumEntries).read() } as usize;
    count
        .checked_mul(size_of::<MIB_IPNET_ROW2>())
        .and_then(|bytes| bytes.checked_add(std::mem::offset_of!(MIB_IPNET_TABLE2, Table)))
        .filter(|bytes| *bytes <= isize::MAX as usize)
        .ok_or_else(|| "GetIpNetTable2 returned an oversized neighbor table".to_string())?;
    // Table is a variable-length trailing array; derive its aligned address
    // directly, without creating a borrow of the generated one-element array.
    let rows = unsafe {
        std::slice::from_raw_parts(
            std::ptr::addr_of!((*pointer).Table).cast::<MIB_IPNET_ROW2>(),
            count,
        )
    };
    let mut neighbors: Vec<_> = rows.iter().filter_map(neighbor_from_row).collect();
    neighbors.sort_unstable();
    neighbors.dedup();
    Ok(neighbors)
}

fn neighbor_from_row(row: &MIB_IPNET_ROW2) -> Option<Neighbor> {
    if unsafe { row.Address.si_family }.0 as u32 != AF_INET
        || row.PhysicalAddressLength != 6
        || ![
            NlnsUnreachable,
            NlnsProbe,
            NlnsDelay,
            NlnsStale,
            NlnsReachable,
            NlnsPermanent,
        ]
        .contains(&row.State)
    {
        return None;
    }
    let mut mac = [0; 6];
    mac.copy_from_slice(&row.PhysicalAddress[..6]);
    if mac == [0; 6] {
        return None;
    }
    let bytes = unsafe { row.Address.Ipv4.sin_addr.S_un.S_un_b };
    Some(Neighbor {
        unreachable: row.State == NlnsUnreachable || unsafe { row.Anonymous.Flags } & 2 != 0,
        interface_index: row.InterfaceIndex.0,
        ip: Ipv4Addr::new(bytes.s_b1, bytes.s_b2, bytes.s_b3, bytes.s_b4),
        mac,
    })
}

/// Look up the MAC for an IP via the ARP table, priming it with a ping first.
/// Only works for hosts on the local subnet (ARP is link-local).
pub fn resolve_mac_for_ip(ip: &str, timeout_ms: u32) -> Option<String> {
    if !is_ipv4(ip) {
        return None;
    }
    prime_then_lookup(
        ip,
        || EchoClient::new()?.ping_host(ip, timeout_ms),
        || lookup_mac_for_ip(ip),
    )
}

fn prime_then_lookup<T>(
    ip: &str,
    prime: impl FnOnce() -> Result<Option<u32>, icmp::Error>,
    lookup: impl FnOnce() -> T,
) -> T {
    if let Err(error) = prime() {
        eprintln!("failed to prime ARP for {ip}: {error}");
    }
    lookup()
}

fn lookup_mac_for_ip(ip: &str) -> Option<String> {
    match read_neighbors() {
        Ok(neighbors) => mac_for_ip(&neighbors, ip),
        Err(error) => {
            eprintln!("failed to look up MAC for {ip}: {error}");
            None
        }
    }
}

fn mac_for_ip(neighbors: &[Neighbor], ip: &str) -> Option<String> {
    let ip = ip.parse::<Ipv4Addr>().ok()?;
    neighbors
        .iter()
        .find(|neighbor| neighbor.ip == ip)
        .map(|neighbor| fmt_mac(&neighbor.mac))
}

/// Read the OS ARP table into a map of normalized-MAC -> IP.
fn read_arp_table() -> Result<HashMap<String, String>, String> {
    read_neighbors().map(|neighbors| arp_map(&neighbors))
}

fn arp_map(neighbors: &[Neighbor]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for neighbor in neighbors {
        map.entry(norm_mac(&fmt_mac(&neighbor.mac)))
            .or_insert_with(|| neighbor.ip.to_string());
    }
    map
}

fn is_ipv4(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
}

/// Ping every address in the local /24 to repopulate the ARP table.
fn sweep_subnet(sample_ip: &str) {
    let ip = match sample_ip.parse::<Ipv4Addr>() {
        Ok(ip) => ip.octets(),
        Err(error) => {
            eprintln!("invalid discovery IPv4 address {sample_ip}: {error}");
            return;
        }
    };
    if let Err(error) = sweep_with(
        [ip[0], ip[1], ip[2]],
        &EchoClient::new,
        &EchoClient::ping_ipv4,
    ) {
        eprintln!("subnet discovery incomplete: {error}");
    }
}

fn sweep_with<C>(
    base: [u8; 3],
    create: &(impl Fn() -> Result<C, icmp::Error> + Sync),
    probe: &(impl Fn(&mut C, Ipv4Addr, u32) -> Result<Option<u32>, icmp::Error> + Sync),
) -> Result<(), String> {
    const WORKERS: usize = 16;
    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(WORKERS);
        let mut errors = Vec::new();
        for worker in 0..WORKERS {
            let spawned = thread::Builder::new().spawn_scoped(scope, move || {
                let mut client = create().map_err(|error| error.to_string())?;
                let mut failures = 0;
                let mut first_error = None;
                for suffix in ((worker + 1)..=254).step_by(WORKERS) {
                    let ip = Ipv4Addr::new(base[0], base[1], base[2], suffix as u8);
                    if let Err(error) = probe(&mut client, ip, 200) {
                        failures += 1;
                        first_error.get_or_insert_with(|| error.to_string());
                    }
                }
                match first_error {
                    Some(error) => Err(format!("{failures} probe failures: {error}")),
                    None => Ok(()),
                }
            });
            match spawned {
                Ok(handle) => handles.push((worker, handle)),
                Err(error) => errors.push(format!("worker {worker} could not start: {error}")),
            }
        }
        for (worker, handle) in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(error)) => errors.push(format!("worker {worker}: {error}")),
                Err(_) => errors.push(format!("worker {worker} panicked")),
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    })
}

/// Keep MAC-pinned targets pointed at the right IP.
fn resolve_macs(targets: &mut [Target], _timeout_ms: u32) {
    if let Err(error) = resolve_macs_with(targets, read_arp_table, |ip| {
        sweep_subnet(ip);
        thread::sleep(Duration::from_millis(2500));
    }) {
        eprintln!("failed to heal MAC-pinned targets: {error}");
    }
}

fn resolve_macs_with(
    targets: &mut [Target],
    mut read: impl FnMut() -> Result<HashMap<String, String>, String>,
    discover: impl FnOnce(&str),
) -> Result<(), String> {
    if !targets.iter().any(|t| t.mac.is_some()) {
        return Ok(());
    }
    let mut arp = read()?;

    let missing = targets
        .iter()
        .filter_map(|t| t.mac.as_deref())
        .any(|m| !arp.contains_key(&norm_mac(m)));
    if missing && let Some(lan) = targets.iter().find(|t| t.ip.starts_with("192.168.")) {
        let ip = lan.ip.clone();
        discover(&ip);
        arp = read()?;
    }

    for t in targets.iter_mut() {
        if let Some(mac) = &t.mac
            && let Some(found) = arp.get(&norm_mac(mac))
            && found != &t.ip
        {
            t.ip = found.clone();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        AUTO_BACKOFF_RUN, AUTO_LADDER, AutoInterval, Neighbor, arp_map, evaluate_alerts,
        mac_for_ip, neighbor_from_row, neighbors_from_native_result, prime_then_lookup,
        read_neighbors, resolve_macs_with, sweep_with, target_loss,
    };
    use crate::config::Target;
    use crate::history::{History, Sample};
    use crate::icmp;
    use std::cell::Cell;
    use std::collections::{BTreeMap, HashMap, HashSet};
    use std::ffi::c_void;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;
    use windows::ifdef::NET_IFINDEX;
    use windows::inaddr::{IN_ADDR, IN_ADDR_0, IN_ADDR_0_0};
    use windows::netioapi::{MIB_IPNET_ROW2, MIB_IPNET_TABLE2};
    use windows::nldef::{
        NlnsDelay, NlnsIncomplete, NlnsMaximum, NlnsPermanent, NlnsProbe, NlnsReachable, NlnsStale,
        NlnsUnreachable,
    };
    use windows::winerror::{ERROR_NOT_FOUND, NO_ERROR};
    use windows::ws2::{ADDRESS_FAMILY, AF_INET, AF_INET6, SOCKADDR_IN, SOCKADDR_INET};

    fn neighbor_row(ip: [u8; 4], mac: [u8; 6], interface_index: u32) -> MIB_IPNET_ROW2 {
        let mut row = MIB_IPNET_ROW2 {
            Address: SOCKADDR_INET {
                Ipv4: SOCKADDR_IN {
                    sin_family: ADDRESS_FAMILY(AF_INET as u16),
                    sin_addr: IN_ADDR {
                        S_un: IN_ADDR_0 {
                            S_un_b: IN_ADDR_0_0 {
                                s_b1: ip[0],
                                s_b2: ip[1],
                                s_b3: ip[2],
                                s_b4: ip[3],
                            },
                        },
                    },
                    ..Default::default()
                },
            },
            InterfaceIndex: NET_IFINDEX(interface_index),
            PhysicalAddressLength: 6,
            State: NlnsReachable,
            ..Default::default()
        };
        row.PhysicalAddress[..6].copy_from_slice(&mac);
        row
    }

    #[repr(C)]
    struct TestNeighborTable {
        count: u32,
        rows: [MIB_IPNET_ROW2; 4],
    }

    thread_local! {
        static TABLE_FREES: Cell<usize> = const { Cell::new(0) };
    }

    unsafe fn free_test_table(pointer: *const c_void) {
        drop(unsafe { Box::from_raw(pointer.cast_mut().cast::<TestNeighborTable>()) });
        TABLE_FREES.with(|count| count.set(count.get() + 1));
    }

    fn test_table(rows: &[MIB_IPNET_ROW2]) -> *mut MIB_IPNET_TABLE2 {
        assert!(rows.len() <= 4);
        let mut table = Box::new(TestNeighborTable {
            count: rows.len() as u32,
            rows: [MIB_IPNET_ROW2::default(); 4],
        });
        table.rows[..rows.len()].copy_from_slice(rows);
        Box::into_raw(table).cast()
    }

    fn snapshot(rows: &[MIB_IPNET_ROW2]) -> Vec<Neighbor> {
        unsafe { neighbors_from_native_result(NO_ERROR, test_table(rows), free_test_table) }
            .unwrap()
    }

    #[test]
    fn native_neighbors_decode_and_filter_cache_entries() {
        let row = neighbor_row([192, 0, 2, 129], [0x0c, 0xef, 0x15, 0, 0xa, 0xff], 8);
        let neighbors = snapshot(&[row]);
        assert_eq!(
            mac_for_ip(&neighbors, "192.0.2.129").as_deref(),
            Some("0C-EF-15-00-0A-FF")
        );
        assert_eq!(arp_map(&neighbors)["0cef15000aff"], "192.0.2.129");
        assert_eq!(mac_for_ip(&neighbors, "192.0.2.130"), None);

        for state in [
            NlnsUnreachable,
            NlnsProbe,
            NlnsDelay,
            NlnsStale,
            NlnsReachable,
            NlnsPermanent,
        ] {
            let changed = MIB_IPNET_ROW2 {
                State: state,
                ..row
            };
            let neighbor = neighbor_from_row(&changed).unwrap();
            assert_eq!(neighbor.unreachable, state == NlnsUnreachable);
        }
        for state in [NlnsIncomplete, NlnsMaximum, -1] {
            assert!(
                neighbor_from_row(&MIB_IPNET_ROW2 {
                    State: state,
                    ..row
                })
                .is_none()
            );
        }
        for length in [0, 5, 7, 32, 33, u32::MAX] {
            assert!(
                neighbor_from_row(&MIB_IPNET_ROW2 {
                    PhysicalAddressLength: length,
                    ..row
                })
                .is_none()
            );
        }
        let mut changed = row;
        changed.PhysicalAddress[..6].fill(0);
        assert!(neighbor_from_row(&changed).is_none());
        changed = row;
        changed.Address = SOCKADDR_INET {
            si_family: ADDRESS_FAMILY(AF_INET6 as u16),
        };
        assert!(neighbor_from_row(&changed).is_none());
        changed = row;
        changed.Anonymous.Flags = 2;
        assert!(neighbor_from_row(&changed).unwrap().unreachable);
        assert!(neighbor_from_row(&neighbor_row([192, 0, 2, 255], [0xff; 6], 8)).is_some());
    }

    #[test]
    fn native_neighbors_select_duplicates_independently_of_row_order() {
        let mac = [0, 1, 2, 3, 4, 5];
        let other_mac = [6, 7, 8, 9, 10, 11];
        let low = neighbor_row([192, 0, 2, 10], mac, 2);
        let high = neighbor_row([192, 0, 2, 10], other_mac, 9);
        let mut unreachable = neighbor_row([192, 0, 2, 2], mac, 1);
        unreachable.State = NlnsUnreachable;
        let rows = [low, high, unreachable, low];
        let neighbors = snapshot(&rows);
        assert_eq!(neighbors.len(), 3);
        assert_eq!(
            mac_for_ip(&neighbors, "192.0.2.10").as_deref(),
            Some("00-01-02-03-04-05")
        );
        assert_eq!(arp_map(&neighbors)["000102030405"], "192.0.2.10");
        let mut reversed = rows;
        reversed.reverse();
        assert_eq!(snapshot(&reversed), neighbors);
        assert_eq!(
            arp_map(&snapshot(&[unreachable]))["000102030405"],
            "192.0.2.2"
        );

        let lower_ip = neighbor_row([192, 0, 2, 2], mac, 2);
        assert_eq!(
            arp_map(&snapshot(&[low, lower_ip]))["000102030405"],
            "192.0.2.2"
        );
        let same_interface = neighbor_row([192, 0, 2, 10], other_mac, 2);
        assert_eq!(
            mac_for_ip(&snapshot(&[same_interface, low]), "192.0.2.10").as_deref(),
            Some("00-01-02-03-04-05")
        );
    }

    #[test]
    fn native_neighbors_distinguish_empty_tables_from_errors_and_release_allocations() {
        TABLE_FREES.with(|count| count.set(0));
        assert!(snapshot(&[]).is_empty());
        let row = neighbor_row([192, 0, 2, 1], [1; 6], 2);
        let neighbors = snapshot(&[row, row]);
        assert_eq!(neighbors.len(), 1);
        assert_eq!(neighbors[0].mac, [1; 6]);
        assert!(
            unsafe {
                neighbors_from_native_result(ERROR_NOT_FOUND, test_table(&[]), free_test_table)
            }
            .unwrap()
            .is_empty()
        );
        assert!(
            unsafe {
                neighbors_from_native_result(ERROR_NOT_FOUND, std::ptr::null_mut(), free_test_table)
            }
            .unwrap()
            .is_empty()
        );
        assert!(
            unsafe {
                neighbors_from_native_result(NO_ERROR, std::ptr::null_mut(), free_test_table)
            }
            .unwrap_err()
            .contains("null table")
        );
        assert!(
            unsafe { neighbors_from_native_result(8, std::ptr::null_mut(), free_test_table) }
                .unwrap_err()
                .contains("GetIpNetTable2 failed with error 8")
        );
        TABLE_FREES.with(|count| assert_eq!(count.get(), 3));
    }

    #[test]
    #[ignore = "reads the host IPv4 neighbor cache; sends no probes"]
    fn native_neighbor_cache_read() {
        let neighbors = read_neighbors().unwrap();
        assert!(neighbors.windows(2).all(|pair| pair[0] < pair[1]));
        eprintln!("read {} usable native IPv4 neighbors", neighbors.len());
    }

    #[test]
    fn healing_preserves_missing_neighbor_trigger_and_second_snapshot() {
        let mut targets = vec![Target::new(
            "Router",
            "192.168.1.1",
            Some("00:01:02:03:04:05"),
        )];
        let mut reads = 0;
        resolve_macs_with(
            &mut targets,
            || {
                reads += 1;
                Ok(if reads == 1 {
                    HashMap::new()
                } else {
                    HashMap::from([("000102030405".into(), "192.168.1.2".into())])
                })
            },
            |ip| assert_eq!(ip, "192.168.1.1"),
        )
        .unwrap();
        assert_eq!(reads, 2);
        assert_eq!(targets[0].ip, "192.168.1.2");

        resolve_macs_with(
            &mut targets,
            || {
                Ok(HashMap::from([(
                    "000102030405".into(),
                    "192.168.1.3".into(),
                )]))
            },
            |_| panic!("present MAC must not trigger discovery"),
        )
        .unwrap();
        assert_eq!(targets[0].ip, "192.168.1.3");

        targets[0].ip = "10.0.0.1".into();
        resolve_macs_with(
            &mut targets,
            || Ok(HashMap::new()),
            |_| panic!("missing MAC without a 192.168 target must not trigger discovery"),
        )
        .unwrap();
        assert_eq!(targets[0].ip, "10.0.0.1");
        targets[0].mac = None;
        resolve_macs_with(
            &mut targets,
            || panic!("no pinned targets must not read neighbors"),
            |_| panic!("no pinned targets must not trigger discovery"),
        )
        .unwrap();
    }

    #[test]
    fn healing_skips_discovery_on_read_error_and_never_applies_a_partial_snapshot() {
        let mut targets = vec![
            Target::new("Router", "192.168.1.1", Some("00-01-02-03-04-05")),
            Target::new("Missing", "192.168.1.3", Some("06-07-08-09-0A-0B")),
        ];
        let result = resolve_macs_with(
            &mut targets,
            || Err("GetIpNetTable2 failed with error 8".into()),
            |_| panic!("an enumeration error must not trigger discovery"),
        );
        assert!(result.unwrap_err().contains("error 8"));
        assert_eq!(targets[0].ip, "192.168.1.1");
        assert_eq!(targets[1].ip, "192.168.1.3");

        let mut reads = 0;
        let result = resolve_macs_with(
            &mut targets,
            || {
                reads += 1;
                if reads == 1 {
                    Ok(HashMap::from([(
                        "000102030405".into(),
                        "192.168.1.2".into(),
                    )]))
                } else {
                    Err("GetIpNetTable2 failed with error 8".into())
                }
            },
            |ip| assert_eq!(ip, "192.168.1.1"),
        );
        assert!(result.unwrap_err().contains("error 8"));
        assert_eq!(reads, 2);
        assert_eq!(targets[0].ip, "192.168.1.1");
        assert_eq!(targets[1].ip, "192.168.1.3");
    }

    #[test]
    fn icmp_discovery_covers_subnet_once_with_bounded_reused_clients() {
        struct Client<'a> {
            calls: usize,
            finished: &'a Mutex<Vec<usize>>,
        }
        impl Drop for Client<'_> {
            fn drop(&mut self) {
                self.finished.lock().unwrap().push(self.calls);
            }
        }

        let created = AtomicUsize::new(0);
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let addresses = Mutex::new(Vec::new());
        let finished = Mutex::new(Vec::new());
        sweep_with(
            [192, 0, 2],
            &|| {
                created.fetch_add(1, Ordering::SeqCst);
                Ok(Client {
                    calls: 0,
                    finished: &finished,
                })
            },
            &|client, ip, timeout| {
                assert_eq!(timeout, 200);
                client.calls += 1;
                let concurrent = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(concurrent, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(1));
                addresses.lock().unwrap().push(ip.octets());
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(None)
            },
        )
        .unwrap();

        assert_eq!(created.load(Ordering::SeqCst), 16);
        assert!((1..=16).contains(&peak.load(Ordering::SeqCst)));
        assert_eq!(active.load(Ordering::SeqCst), 0);
        let mut addresses = addresses.into_inner().unwrap();
        addresses.sort();
        let expected: Vec<_> = (1..=254).map(|suffix| [192, 0, 2, suffix]).collect();
        assert_eq!(addresses, expected);
        let finished = finished.into_inner().unwrap();
        assert_eq!(finished.len(), 16);
        assert!(finished.iter().all(|calls| matches!(calls, 15 | 16)));
        assert_eq!(finished.iter().sum::<usize>(), 254);
    }

    #[test]
    fn icmp_discovery_reports_api_failures_and_still_attempts_remaining_addresses() {
        let attempts = AtomicUsize::new(0);
        let result = sweep_with([192, 0, 2], &|| Ok(()), &|_, ip, _| {
            attempts.fetch_add(1, Ordering::SeqCst);
            if ip.octets()[3] == 1 {
                Err(icmp::Error::Native {
                    operation: "test probe",
                    code: 87,
                })
            } else {
                Ok(None)
            }
        });
        assert_eq!(attempts.load(Ordering::SeqCst), 254);
        assert!(result.unwrap_err().contains("1 probe failures"));
    }

    #[test]
    fn icmp_discovery_reports_client_creation_failure() {
        let result = sweep_with(
            [192, 0, 2],
            &|| {
                Err::<(), _>(icmp::Error::Native {
                    operation: "test create",
                    code: 8,
                })
            },
            &|_, _, _| panic!("must not probe without a client"),
        );
        assert!(result.unwrap_err().contains("test create"));
    }

    #[test]
    fn icmp_discovery_reports_worker_panics_without_unwinding_monitor() {
        let result = sweep_with([192, 0, 2], &|| Ok(()), &|_, _, _| {
            panic!("simulated probe panic")
        });
        assert!(result.unwrap_err().contains("panicked"));
    }

    #[test]
    fn icmp_priming_always_proceeds_to_arp_lookup() {
        for priming in [
            Ok(Some(1)),
            Ok(None),
            Err(icmp::Error::Native {
                operation: "test priming",
                code: 87,
            }),
        ] {
            let calls = std::cell::Cell::new(0);
            let mac = prime_then_lookup(
                "192.0.2.1",
                || priming,
                || {
                    calls.set(calls.get() + 1);
                    mac_for_ip(
                        &snapshot(&[neighbor_row(
                            [192, 0, 2, 1],
                            [0, 0x11, 0x22, 0x33, 0x44, 0x55],
                            2,
                        )]),
                        "192.0.2.1",
                    )
                },
            );
            assert_eq!(mac.as_deref(), Some("00-11-22-33-44-55"));
            assert_eq!(calls.get(), 1);
        }
    }

    /// `drops` failures followed by `replies` successes, one second apart,
    /// starting at `now`.
    fn history(name: &str, drops: usize, replies: usize, now: i64) -> History {
        let mut samples = Vec::new();
        for i in 0..(drops + replies) {
            let mut values = BTreeMap::new();
            values.insert(name.to_string(), (i >= drops).then_some(10));
            samples.push(Sample {
                t: now + i as i64 * 1_000,
                v: values,
            });
        }
        History { samples }
    }

    #[test]
    fn calculates_loss_for_measured_samples() {
        let history = history("Router", 2, 8, 1_000);
        assert_eq!(target_loss(&history, "Router", 0), (10, 20));
        assert_eq!(target_loss(&history, "Other", 0), (0, 0));
    }

    /// A minute of health sampled every 10 s next to a minute of loss sampled
    /// every second is ~50% loss — by raw sample count it would read as 90%.
    #[test]
    fn weights_loss_by_elapsed_time_not_sample_count() {
        let mut samples = Vec::new();
        let mut push = |t: i64, ok: bool| {
            let mut values = BTreeMap::new();
            values.insert("Router".to_string(), ok.then_some(10));
            samples.push(Sample { t, v: values });
        };
        for i in 0..=6 {
            push(i * 10_000, true);
        }
        for i in 61..=120 {
            push(i * 1_000, false);
        }
        let history = History { samples };
        let (measured, loss) = target_loss(&history, "Router", 0);
        assert_eq!(measured, 67);
        // 60 s dropped against 60 s healthy plus the leading sample's default.
        assert_eq!(loss, 49);
    }

    #[test]
    fn a_slow_healthy_sample_outweighs_a_fast_dropped_one() {
        let mut samples = Vec::new();
        let mut push = |t: i64, ok: bool| {
            let mut values = BTreeMap::new();
            values.insert("Router".to_string(), ok.then_some(10));
            samples.push(Sample { t, v: values });
        };
        push(0, true);
        push(1_000, false); // 1 s of loss
        push(11_000, true); // 10 s of health
        let history = History { samples };
        let (measured, loss) = target_loss(&history, "Router", 0);
        assert_eq!(measured, 3);
        // 1 s dropped out of 1 s + 10 s + the leading sample's 1 s default.
        assert_eq!(loss, 8);
    }

    #[test]
    fn auto_snaps_to_the_fastest_rung_on_any_loss() {
        let mut auto = AutoInterval::default();
        assert_eq!(auto.interval_ms(), AUTO_LADDER[AUTO_LADDER.len() - 1]);
        auto.on_loss();
        assert_eq!(auto.interval_ms(), AUTO_LADDER[0]);
        assert_eq!(auto.clean_needed(), Some(AUTO_BACKOFF_RUN));
    }

    #[test]
    fn auto_backs_off_one_rung_per_clean_run() {
        let mut auto = AutoInterval::default();
        auto.on_loss();
        for rung in 1..AUTO_LADDER.len() {
            for _ in 0..AUTO_BACKOFF_RUN - 1 {
                auto.on_clean_round();
                assert_eq!(auto.interval_ms(), AUTO_LADDER[rung - 1]);
            }
            auto.on_clean_round();
            assert_eq!(auto.interval_ms(), AUTO_LADDER[rung]);
        }
        // Already slowest: stays there and stops advertising a countdown.
        auto.on_clean_round();
        assert_eq!(auto.interval_ms(), AUTO_LADDER[AUTO_LADDER.len() - 1]);
        assert_eq!(auto.clean_needed(), None);
    }

    #[test]
    fn auto_restarts_the_clean_run_after_a_relapse() {
        let mut auto = AutoInterval::default();
        auto.on_loss();
        for _ in 0..AUTO_BACKOFF_RUN - 1 {
            auto.on_clean_round();
        }
        auto.on_loss();
        assert_eq!(auto.interval_ms(), AUTO_LADDER[0]);
        assert_eq!(auto.clean_needed(), Some(AUTO_BACKOFF_RUN));
    }

    #[test]
    fn waits_for_ten_samples_and_uses_strict_threshold() {
        let target = Target::new("Router", "192.168.1.1", None);
        let mut alerted = HashSet::new();
        assert!(
            evaluate_alerts(
                &history("Router", 9, 0, 1_000),
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            )
            .is_empty()
        );
        assert!(
            evaluate_alerts(
                &history("Router", 3, 17, 1_000),
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            )
            .is_empty()
        );
    }

    #[test]
    fn alerts_once_then_rearms_after_recovery() {
        let target = Target::new("Router", "192.168.1.1", None);
        let mut alerted = HashSet::new();
        let unhealthy = history("Router", 2, 8, 1_000);
        assert_eq!(
            evaluate_alerts(
                &unhealthy,
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            ),
            vec![("Router".to_string(), 20)]
        );
        assert!(
            evaluate_alerts(
                &unhealthy,
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            )
            .is_empty()
        );

        let healthy = history("Router", 0, 10, 1_000);
        assert!(
            evaluate_alerts(
                &healthy,
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            )
            .is_empty()
        );
        assert_eq!(
            evaluate_alerts(
                &unhealthy,
                std::slice::from_ref(&target),
                10,
                15,
                &mut alerted,
                1_000,
            ),
            vec![("Router".to_string(), 20)]
        );
    }

    #[test]
    fn combines_crossings_and_forgets_removed_targets() {
        let targets = vec![
            Target::new("Router", "192.168.1.1", None),
            Target::new("Internet", "8.8.8.8", None),
        ];
        let mut combined = History::default();
        for i in 0..10 {
            let mut values = BTreeMap::new();
            values.insert("Router".to_string(), (i >= 2).then_some(10));
            values.insert("Internet".to_string(), (i >= 3).then_some(10));
            combined.samples.push(Sample {
                t: 1_000 - (9 - i) * 1_000,
                v: values,
            });
        }
        let mut alerted = HashSet::new();
        assert_eq!(
            evaluate_alerts(&combined, &targets, 10, 15, &mut alerted, 1_000),
            vec![("Router".to_string(), 20), ("Internet".to_string(), 30),]
        );

        evaluate_alerts(&combined, &targets[1..], 10, 15, &mut alerted, 1_000);
        assert!(!alerted.contains("Router"));
    }
}
