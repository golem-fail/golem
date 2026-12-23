//! RAM-aware adaptive concurrency for device launches.
//!
//! Before launching a new simulator or emulator the system checks available
//! system RAM and enforces a maximum concurrency limit.  Launches are
//! staggered so the host is never overwhelmed.

use anyhow::Result;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// Tunables for adaptive device concurrency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConcurrencyConfig {
    /// Hard upper bound on simultaneously running devices.
    pub max_concurrency: usize,
    /// Minimum free RAM (MB) required before booting a device. 0 turns the
    /// check off.
    pub min_free_ram_mb: u64,
    /// Minimum free disk space (MB) required before creating a new device.
    /// Default: 50,000 MB (50 GB) — safe for dev laptops. CI can lower this.
    pub min_free_disk_mb: u64,
    /// Minimum delay in milliseconds between successive launches.
    pub launch_delay_ms: u64,
}

impl Default for ConcurrencyConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 4,
            min_free_ram_mb: 2048,
            min_free_disk_mb: 50_000,
            launch_delay_ms: 2000,
        }
    }
}

// ---------------------------------------------------------------------------
// RAM provider (injectable for testing)
// ---------------------------------------------------------------------------

/// Trait that abstracts over reading available system memory.
///
/// Implement this for real OS queries *and* for deterministic test doubles.
pub trait RamProvider: Send + Sync {
    /// Return currently available RAM in megabytes.
    fn available_ram_mb(&self) -> Result<u64>;
}

/// Default provider that queries the real operating system.
pub struct SystemRamProvider;

impl RamProvider for SystemRamProvider {
    fn available_ram_mb(&self) -> Result<u64> {
        get_available_ram_mb()
    }
}

// ---------------------------------------------------------------------------
// Real RAM query
// ---------------------------------------------------------------------------

/// Check current available system RAM in megabytes.
///
/// * **macOS** – parses `vm_stat` page-size and free/inactive/speculative
///   counts.
/// * **Linux** – reads `MemAvailable` from `/proc/meminfo`.
/// * **Other** – returns a generous default so nothing blocks.
pub fn get_available_ram_mb() -> Result<u64> {
    #[cfg(target_os = "macos")]
    {
        get_available_ram_mb_macos()
    }
    #[cfg(target_os = "linux")]
    {
        get_available_ram_mb_linux()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        // Generous fallback so we never block on unsupported platforms.
        Ok(16384)
    }
}

#[cfg(target_os = "macos")]
fn get_available_ram_mb_macos() -> Result<u64> {
    use std::process::Command;

    let output = Command::new("vm_stat").output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(parse_vm_stat(&text))
}

/// Parse `vm_stat` output into available RAM in megabytes.
///
/// Counts what macOS hands out without swapping: free pages, plus the larger
/// of its two overlapping groups of reclaimable pages (inactive and
/// speculative; file-backed and purgeable). `vm_stat` doesn't say how far they
/// overlap, so adding them up would count pages twice. Page size comes from
/// the first line (16384 if absent). Missing fields contribute 0.
#[cfg(any(target_os = "macos", test))]
fn parse_vm_stat(text: &str) -> u64 {
    // First line: "Mach Virtual Memory Statistics: (page size of NNNN bytes)"
    let page_size: u64 = text
        .lines()
        .next()
        .and_then(|line| {
            line.split("page size of ")
                .nth(1)
                .and_then(|s| s.trim_end_matches(" bytes)").parse().ok())
        })
        .unwrap_or(16384);

    let page_value = |key: &str| -> u64 {
        text.lines()
            .find(|l| l.starts_with(key))
            .and_then(|l| {
                l.split(':')
                    .nth(1)
                    .map(|v| v.trim().trim_end_matches('.'))
                    .and_then(|v| v.parse::<u64>().ok())
            })
            .unwrap_or(0)
    };

    let free = page_value("Pages free");
    let inactive = page_value("Pages inactive");
    let speculative = page_value("Pages speculative");

    let file_backed = page_value("File-backed pages");
    let purgeable = page_value("Pages purgeable");

    let reclaimable = (inactive + speculative).max(file_backed + purgeable);
    let available_bytes = (free + reclaimable) * page_size;
    available_bytes / (1024 * 1024)
}

#[cfg(target_os = "linux")]
fn get_available_ram_mb_linux() -> Result<u64> {
    let contents = std::fs::read_to_string("/proc/meminfo")?;
    parse_meminfo(&contents)
}

/// Parse `/proc/meminfo` contents into available RAM in megabytes.
///
/// Reads the `MemAvailable:` line (value in kB) and converts to MiB. Errors if
/// the line is absent or its value cannot be parsed.
#[cfg(any(target_os = "linux", test))]
fn parse_meminfo(contents: &str) -> Result<u64> {
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("MemAvailable:") {
            let kb: u64 = rest
                .trim()
                .trim_end_matches("kB")
                .trim()
                .parse()
                .map_err(|e| anyhow::anyhow!("failed to parse MemAvailable: {e}"))?;
            return Ok(kb / 1024);
        }
    }
    anyhow::bail!("MemAvailable not found in /proc/meminfo")
}

// ---------------------------------------------------------------------------
// Disk space query
// ---------------------------------------------------------------------------

/// Check current available disk space in megabytes on the volume containing
/// the current working directory.
///
/// Uses `statvfs` on macOS and Linux.
pub fn get_available_disk_mb() -> Result<u64> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;

    let path = CString::new(".").expect("CString::new failed");
    let mut stat = MaybeUninit::<libc::statvfs>::uninit();

    // SAFETY: `path` is a valid, NUL-terminated `CString` pointer that lives
    // for the duration of this call, and `stat` is a properly aligned
    // `MaybeUninit<libc::statvfs>` whose backing memory is writable for the
    // whole call, satisfying `statvfs`'s pointer-validity requirements.
    let result = unsafe { libc::statvfs(path.as_ptr(), stat.as_mut_ptr()) };
    if result != 0 {
        anyhow::bail!("statvfs failed: {}", std::io::Error::last_os_error());
    }

    // SAFETY: `result == 0` above confirms `statvfs` returned success, which
    // per POSIX means it fully populated `stat`, so treating it as
    // initialized is sound.
    let stat = unsafe { stat.assume_init() };
    // `f_bavail` is u32 on macOS and u64 on Linux, where the cast is a no-op.
    #[allow(clippy::unnecessary_cast)]
    let available_bytes = stat.f_bavail as u64 * stat.f_frsize;
    Ok(available_bytes / (1024 * 1024))
}

/// Check whether there is sufficient disk space to create a new device.
///
/// Returns `true` if available disk minus `estimated_device_size_mb` is
/// still above `config.min_free_disk_mb`.
pub fn has_sufficient_disk(
    config: &ConcurrencyConfig,
    estimated_device_size_mb: u64,
) -> Result<bool> {
    let available = get_available_disk_mb()?;
    Ok(available >= config.min_free_disk_mb + estimated_device_size_mb)
}

// ---------------------------------------------------------------------------
// Resource snapshot
// ---------------------------------------------------------------------------

/// System-resource availability at a point in time. Distinct from
/// `PerfSnapshot` (which measures *app footprint* — how much RAM/disk
/// the app under test is consuming). `ResourceSnapshot` measures *system
/// headroom* — how much capacity remains on the host and on the device.
///
/// Used by:
/// - Pre-boot gating (do we have room for another sim/emu?)
/// - Recovery messaging (was low disk a contributing cause?)
/// - On-failure capture (host pressure when a step timed out?)
///
/// All fields are `Option` so partial captures (e.g. host-only, device
/// unreachable) still record the data we *can* get.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceSnapshot {
    pub host_free_disk_mb: Option<u64>,
    pub host_free_ram_mb: Option<u64>,
    /// `/data` free space on a specific Android device when udid passed.
    /// None for host-only captures or unreachable devices.
    pub device_free_disk_mb: Option<u64>,
}

impl ResourceSnapshot {
    /// Capture host metrics only. Used pre-boot and at host-level failure
    /// points (no device context).
    pub async fn capture_host() -> Self {
        Self {
            host_free_disk_mb: get_available_disk_mb().ok(),
            host_free_ram_mb: get_available_ram_mb().ok(),
            device_free_disk_mb: None,
        }
    }

    /// Capture host + the given device's `/data` partition free space.
    /// Android-only for now; iOS recovery can extend with a separate path
    /// (`xcrun simctl` doesn't expose free space directly).
    pub async fn capture_with_android_device(udid: &str) -> Self {
        let mut snap = Self::capture_host().await;
        snap.device_free_disk_mb = android_device_free_disk_mb(udid).await;
        snap
    }

    /// iOS simulator data lives on the host filesystem (under
    /// `~/Library/Developer/CoreSimulator/Devices/<UDID>/data`), so the
    /// simulator's "free space" equals the host's. Mirror the host
    /// value into `device_free_disk_mb` so consumers can read the same
    /// field regardless of platform. Physical iOS is a different story
    /// (needs `xcrun devicectl device info storage` or similar) and is
    /// roadmapped separately.
    pub async fn capture_with_ios_simulator() -> Self {
        let snap = Self::capture_host().await;
        Self {
            device_free_disk_mb: snap.host_free_disk_mb,
            ..snap
        }
    }
}

/// Free MiB on `/data` on the given Android device, via `adb shell df`.
/// Returns None if the device is unreachable or output unparseable.
async fn android_device_free_disk_mb(udid: &str) -> Option<u64> {
    let out = tokio::process::Command::new("adb")
        .args(["-s", udid, "shell", "df", "-k", "/data"])
        .output()
        .await
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout);
    parse_df_output(&s)
}

/// Parse `df -k /data` output into free MiB.
///
/// Reads the second line (skipping the header), takes the 4th whitespace
/// column (Available, in kB) and converts to MiB. Returns None if the line or
/// column is missing or unparseable.
fn parse_df_output(text: &str) -> Option<u64> {
    let line = text.lines().nth(1)?;
    let avail_kb: u64 = line.split_whitespace().nth(3)?.parse().ok()?;
    Some(avail_kb / 1024)
}

// ---------------------------------------------------------------------------
// Decision logic
// ---------------------------------------------------------------------------

/// Too little free RAM to boot a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RamShortage {
    pub free_mb: u64,
    pub needed_mb: u64,
}

impl std::fmt::Display for RamShortage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} MB of memory free, {} MB needed to boot a device",
            self.free_mb, self.needed_mb
        )
    }
}

/// The shortage that stops a device from booting, if there is one.
///
/// A failed RAM query reports none: the host may have plenty, and a refusal
/// that no amount of waiting can lift would block every run on it.
pub fn ram_shortage(needed_mb: u64, ram_provider: &dyn RamProvider) -> Option<RamShortage> {
    let free_mb = ram_provider.available_ram_mb().ok()?;
    (free_mb < needed_mb).then_some(RamShortage { free_mb, needed_mb })
}

// ---------------------------------------------------------------------------
// Launch planning
// ---------------------------------------------------------------------------

/// A computed plan describing the order and parallelism of device launches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchPlan {
    /// Device IDs in the order they should be launched.
    pub device_order: Vec<String>,
    /// Maximum number of devices to run in parallel.
    pub max_parallel: usize,
}

/// Build a [`LaunchPlan`] from a list of device identifiers and a
/// [`ConcurrencyConfig`].
///
/// The plan preserves the caller-supplied ordering and caps parallelism at the
/// lesser of `config.max_concurrency` and the total device count.
pub fn plan_launches(device_ids: &[String], config: &ConcurrencyConfig) -> LaunchPlan {
    LaunchPlan {
        device_order: device_ids.to_vec(),
        max_parallel: config.max_concurrency.min(device_ids.len()),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- Test doubles -------------------------------------------------------

    /// A [`RamProvider`] that always returns a fixed value.
    struct FixedRamProvider(u64);

    impl RamProvider for FixedRamProvider {
        fn available_ram_mb(&self) -> Result<u64> {
            Ok(self.0)
        }
    }

    /// A [`RamProvider`] that always fails.
    struct FailingRamProvider;

    impl RamProvider for FailingRamProvider {
        fn available_ram_mb(&self) -> Result<u64> {
            anyhow::bail!("simulated RAM query failure")
        }
    }

    // -- Helpers ------------------------------------------------------------

    fn ids(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| (*s).to_string()).collect()
    }

    // -- Tests --------------------------------------------------------------

    // 1. Default configuration values.
    #[test]
    fn default_config_has_expected_values() {
        let cfg = ConcurrencyConfig::default();
        assert_eq!(cfg.max_concurrency, 4);
        assert_eq!(cfg.min_free_ram_mb, 2048);
        assert_eq!(cfg.min_free_disk_mb, 50_000);
        assert_eq!(cfg.launch_delay_ms, 2000);
    }

    // 5. plan_launches respects max_concurrency.
    #[test]
    fn plan_launches_caps_at_max_concurrency() {
        let cfg = ConcurrencyConfig {
            max_concurrency: 2,
            ..ConcurrencyConfig::default()
        };
        let plan = plan_launches(&ids(&["a", "b", "c", "d"]), &cfg);
        assert_eq!(plan.max_parallel, 2);
    }

    // 6. Fewer devices than max_concurrency.
    #[test]
    fn plan_launches_with_fewer_devices_than_max() {
        let cfg = ConcurrencyConfig {
            max_concurrency: 8,
            ..ConcurrencyConfig::default()
        };
        let plan = plan_launches(&ids(&["x", "y"]), &cfg);
        assert_eq!(plan.max_parallel, 2);
    }

    // 7. Device order is preserved.
    #[test]
    fn plan_launches_preserves_device_order() {
        let cfg = ConcurrencyConfig::default();
        let input = ids(&["delta", "alpha", "charlie", "bravo"]);
        let plan = plan_launches(&input, &cfg);
        assert_eq!(plan.device_order, input);
    }

    // 8. Empty device list produces empty plan.
    #[test]
    fn plan_launches_empty_device_list() {
        let cfg = ConcurrencyConfig::default();
        let plan = plan_launches(&[], &cfg);
        assert!(plan.device_order.is_empty());
        assert_eq!(plan.max_parallel, 0);
    }

    // 9. max_parallel is min(max_concurrency, device_count).
    #[test]
    fn max_parallel_is_min_of_concurrency_and_count() {
        let cfg = ConcurrencyConfig {
            max_concurrency: 3,
            ..ConcurrencyConfig::default()
        };
        // Exactly at max
        let plan = plan_launches(&ids(&["a", "b", "c"]), &cfg);
        assert_eq!(plan.max_parallel, 3);

        // Below max
        let plan = plan_launches(&ids(&["a"]), &cfg);
        assert_eq!(plan.max_parallel, 1);

        // Above max
        let plan = plan_launches(&ids(&["a", "b", "c", "d", "e"]), &cfg);
        assert_eq!(plan.max_parallel, 3);
    }

    // 10. ram_shortage at, above and below the minimum.
    #[test]
    fn ram_shortage_only_below_the_minimum() {
        assert_eq!(ram_shortage(2048, &FixedRamProvider(8192)), None);
        assert_eq!(ram_shortage(2048, &FixedRamProvider(2048)), None);
        assert_eq!(
            ram_shortage(2048, &FixedRamProvider(2047)),
            Some(RamShortage {
                free_mb: 2047,
                needed_mb: 2048
            })
        );
        assert_eq!(
            ram_shortage(0, &FixedRamProvider(0)),
            None,
            "a minimum of 0 SHALL turn the check off"
        );
    }

    // 11. A host that can't be asked is not short.
    #[test]
    fn ram_shortage_is_none_when_the_query_fails() {
        assert_eq!(ram_shortage(2048, &FailingRamProvider), None);
    }

    // 14. get_available_ram_mb returns a plausible value on the host OS.
    #[test]
    fn get_available_ram_mb_returns_positive_value() {
        let mb = get_available_ram_mb().expect("should query system RAM");
        assert!(mb > 0, "available RAM SHALL be positive, got {mb}");
    }

    // 15. SystemRamProvider implements RamProvider correctly.
    #[test]
    fn system_ram_provider_returns_positive_value() {
        let provider = SystemRamProvider;
        let mb = provider
            .available_ram_mb()
            .expect("should query system RAM");
        assert!(mb > 0, "available RAM SHALL be positive, got {mb}");
    }

    // 16. ConcurrencyConfig equality.
    #[test]
    fn concurrency_config_equality() {
        let a = ConcurrencyConfig::default();
        let b = ConcurrencyConfig::default();
        assert_eq!(a, b);

        let c = ConcurrencyConfig {
            max_concurrency: 8,
            ..ConcurrencyConfig::default()
        };
        assert_ne!(a, c);
    }

    // 17. LaunchPlan equality.
    #[test]
    fn launch_plan_equality() {
        let cfg = ConcurrencyConfig::default();
        let p1 = plan_launches(&ids(&["a", "b"]), &cfg);
        let p2 = plan_launches(&ids(&["a", "b"]), &cfg);
        assert_eq!(p1, p2);
    }

    // 18. plan_launches threads the caller's device order verbatim into
    //     device_order (not sorted/dedup'd), while max_parallel stays equal
    //     across both inputs of the same length.
    #[test]
    fn launch_plan_inequality_on_different_order() {
        let cfg = ConcurrencyConfig::default();
        let p1 = plan_launches(&ids(&["a", "b"]), &cfg);
        let p2 = plan_launches(&ids(&["b", "a"]), &cfg);
        // 1. Each plan's device_order matches its own input verbatim.
        assert_eq!(p1.device_order, ids(&["a", "b"]));
        assert_eq!(p2.device_order, ids(&["b", "a"]));
        // 2. Same length → identical parallelism cap regardless of order.
        assert_eq!(p1.max_parallel, p2.max_parallel);
    }

    // 19. get_available_disk_mb returns a plausible value on the host OS.
    #[test]
    fn get_available_disk_mb_returns_positive_value() {
        let mb = get_available_disk_mb().expect("should query disk space");
        assert!(mb > 0, "available disk SHALL be positive, got {mb}");
    }

    // 20. has_sufficient_disk is true when threshold + estimate is trivially
    //     small (zero minimum, zero estimated device size).
    #[test]
    fn has_sufficient_disk_true_when_requirement_trivial() {
        let cfg = ConcurrencyConfig {
            min_free_disk_mb: 0,
            ..ConcurrencyConfig::default()
        };
        let ok = has_sufficient_disk(&cfg, 0).expect("should query disk space");
        assert!(ok, "any nonzero free disk SHALL satisfy a zero requirement");
    }

    // 21. has_sufficient_disk is false when the minimum requirement exceeds
    //     any conceivable free space. min_free_disk_mb + estimate sums to
    //     exactly u64::MAX here (no overflow), so the comparison
    //     `available >= u64::MAX` is what fails the check.
    #[test]
    fn has_sufficient_disk_false_when_requirement_unsatisfiable() {
        let cfg = ConcurrencyConfig {
            min_free_disk_mb: u64::MAX - 1,
            ..ConcurrencyConfig::default()
        };
        let ok = has_sufficient_disk(&cfg, 1).expect("should query disk space");
        assert!(
            !ok,
            "a requirement larger than the volume SHALL fail the check"
        );
    }

    // 23. capture_host populates host fields and leaves device field None.
    #[tokio::test]
    async fn capture_host_records_host_only() {
        let snap = ResourceSnapshot::capture_host().await;
        assert!(
            snap.host_free_disk_mb.is_some(),
            "host disk SHALL be captured"
        );
        assert!(
            snap.host_free_ram_mb.is_some(),
            "host RAM SHALL be captured"
        );
        assert_eq!(
            snap.device_free_disk_mb, None,
            "host-only capture SHALL leave device field None"
        );
    }

    // 24. capture_with_ios_simulator mirrors host disk into the device field.
    #[tokio::test]
    async fn capture_with_ios_simulator_mirrors_host_disk() {
        let snap = ResourceSnapshot::capture_with_ios_simulator().await;
        assert_eq!(
            snap.device_free_disk_mb, snap.host_free_disk_mb,
            "iOS simulator device disk SHALL mirror host disk"
        );
    }

    // -- parse_vm_stat ------------------------------------------------------

    // 25. parse_vm_stat sums free/inactive/speculative pages times page size.
    #[test]
    fn parse_vm_stat_sums_pages_with_declared_page_size() {
        // 1. Page size 4096 bytes; 256+256+512 = 1024 pages = 4 MiB.
        let text = "Mach Virtual Memory Statistics: (page size of 4096 bytes)\n\
            Pages free:                                  256.\n\
            Pages inactive:                              256.\n\
            Pages speculative:                           512.\n";
        assert_eq!(
            parse_vm_stat(text),
            4,
            "1024 pages * 4096 bytes SHALL be 4 MiB"
        );
    }

    // 25b. File-backed and purgeable pages are reclaimable too, and overlap
    // the inactive ones, so the larger group counts and never both.
    #[test]
    fn parse_vm_stat_counts_the_larger_reclaimable_group_once() {
        let text = |inactive: u64, file_backed: u64| {
            format!(
                "Mach Virtual Memory Statistics: (page size of 4096 bytes)\n\
                 Pages free:                                  256.\n\
                 Pages inactive:                         {inactive}.\n\
                 Pages purgeable:                             256.\n\
                 File-backed pages:                    {file_backed}.\n"
            )
        };
        assert_eq!(parse_vm_stat(&text(256, 512)), 4);
        assert_eq!(parse_vm_stat(&text(1792, 512)), 8);
    }

    // 26. parse_vm_stat defaults page size to 16384 when first line lacks it.
    #[test]
    fn parse_vm_stat_defaults_page_size_when_absent() {
        // 1. No "page size of" marker → default 16384; 64 pages = 1 MiB.
        let text = "Some unrelated header line\n\
            Pages free:                                   64.\n";
        assert_eq!(
            parse_vm_stat(text),
            1,
            "64 pages * default 16384 bytes SHALL be 1 MiB"
        );
    }

    // 27. parse_vm_stat treats missing page categories as zero.
    #[test]
    fn parse_vm_stat_missing_categories_count_zero() {
        // 1. Only "Pages free" present; others absent → counted as 0.
        let text = "Mach Virtual Memory Statistics: (page size of 4096 bytes)\n\
            Pages free:                                  256.\n";
        // 256 pages * 4096 = 1 MiB.
        assert_eq!(
            parse_vm_stat(text),
            1,
            "absent categories SHALL contribute zero pages"
        );
    }

    // 28. parse_vm_stat on empty input yields zero.
    #[test]
    fn parse_vm_stat_empty_input_is_zero() {
        assert_eq!(parse_vm_stat(""), 0, "empty vm_stat SHALL yield 0 MiB");
    }

    // -- parse_meminfo ------------------------------------------------------

    // 29. parse_meminfo reads MemAvailable kB and converts to MiB.
    #[test]
    fn parse_meminfo_reads_mem_available() {
        let text = "MemTotal:       16384000 kB\n\
            MemFree:         1024000 kB\n\
            MemAvailable:    2097152 kB\n";
        // 2097152 kB / 1024 = 2048 MiB.
        let mb = parse_meminfo(text).expect("MemAvailable SHALL parse");
        assert_eq!(mb, 2048, "2097152 kB SHALL convert to 2048 MiB");
    }

    // 30. parse_meminfo errors when MemAvailable is absent.
    #[test]
    fn parse_meminfo_missing_field_errors() {
        let text = "MemTotal:       16384000 kB\nMemFree: 1024000 kB\n";
        let err = parse_meminfo(text).expect_err("absent MemAvailable SHALL error");
        assert!(
            err.to_string().contains("MemAvailable not found"),
            "error SHALL name the missing field, got: {err}"
        );
    }

    // 31. parse_meminfo errors when the value is non-numeric.
    #[test]
    fn parse_meminfo_unparseable_value_errors() {
        let text = "MemAvailable:    not_a_number kB\n";
        let err = parse_meminfo(text).expect_err("non-numeric value SHALL error");
        assert!(
            err.to_string().contains("failed to parse MemAvailable"),
            "error SHALL describe the parse failure, got: {err}"
        );
    }

    // -- parse_df_output ----------------------------------------------------

    // 32. parse_df_output reads the Available column (4th) in kB → MiB.
    #[test]
    fn parse_df_output_reads_available_column() {
        let text = "Filesystem     1K-blocks    Used Available Use% Mounted on\n\
            /dev/block/dm-1 100000000 40000000 2097152  40% /data\n";
        // Available = 2097152 kB / 1024 = 2048 MiB.
        let mb = parse_df_output(text).expect("df Available SHALL parse");
        assert_eq!(mb, 2048, "2097152 kB SHALL convert to 2048 MiB");
    }

    // 33. parse_df_output returns None when the data line is missing.
    #[test]
    fn parse_df_output_missing_data_line_is_none() {
        // 1. Header only, no second line.
        let text = "Filesystem 1K-blocks Used Available Use% Mounted on\n";
        assert_eq!(
            parse_df_output(text),
            None,
            "header-only df output SHALL yield None"
        );
    }

    // 34. parse_df_output returns None when the Available column is absent.
    #[test]
    fn parse_df_output_short_data_line_is_none() {
        // 1. Data line has fewer than 4 columns.
        let text = "Filesystem 1K-blocks Used Available\n/dev/block one two\n";
        assert_eq!(
            parse_df_output(text),
            None,
            "data line lacking the Available column SHALL yield None"
        );
    }

    // 35. parse_df_output returns None when the Available column is non-numeric.
    #[test]
    fn parse_df_output_non_numeric_available_is_none() {
        let text = "Filesystem 1K-blocks Used Available Use% Mounted on\n\
            /dev/block 100 40 xyz 40% /data\n";
        assert_eq!(
            parse_df_output(text),
            None,
            "non-numeric Available SHALL yield None"
        );
    }
}
