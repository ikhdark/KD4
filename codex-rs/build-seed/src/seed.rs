//! Owns the decision to seed a target directory and the work of doing it.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crate::cargo_launch::CargoBuild;
use crate::donors::Donor;
use crate::donors::Donors;
use crate::units::Moved;
use crate::units::Unit;

const MAX_WORKERS: usize = 16;
/// Every unit counts on its own, so stopping early keeps what was done.
const TIME_LIMIT: Duration = Duration::from_secs(20);
/// The features of a dependency follow from the selected packages. Another selection left about
/// a fifth of the dependencies in a variant that does not fit.
const SAME_SELECTION: usize = 2;
const BUILD: &str = "build";
/// Cargo holds these while it builds.
const LOCKS: [&str; 2] = [".cargo-build-lock", ".cargo-lock"];
const CACHE_TAG: &str = "CACHEDIR.TAG";
/// The signature is fixed by the Cache Directory Tagging Specification.
const CACHE_TAG_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n\
    # This file is a cache directory tag created by cargo.\n\
    # For information about cache directory tags see https://bford.info/cachedir/\n";

/// What one seeding did, for the diagnostics of the session.
#[derive(Debug, Default, serde::Serialize)]
pub struct SeedReport {
    pub target: PathBuf,
    pub donor: PathBuf,
    pub units: usize,
    pub linked_bytes: u64,
    pub copied_bytes: u64,
    pub elapsed_ms: u128,
    pub stopped_early: bool,
}

#[derive(Debug)]
pub enum SeedOutcome {
    /// The directory already holds units, or another build is filling it.
    NotCold,
    /// No earlier build of the same recipe has anything to offer.
    NoDonor,
    Seeded(SeedReport),
}

/// Fills a cold target directory before its first build, then remembers it for later ones.
/// Blocking until it is done or `stop` is set. An error leaves the directory as usable as before.
pub fn seed(build: &CargoBuild, home: &Path, stop: &AtomicBool) -> io::Result<SeedOutcome> {
    let donors = Donors::of(home);
    let outcome = fill(build, &donors, stop);
    // A cancelled launch fills nothing.
    if !stop.load(Ordering::Relaxed) {
        donors.add(build)?;
    }
    outcome
}

/// Takes everything from one donor, and only into a directory without any unit.
///
/// The identity that rustc gives a crate can cover the folder of its generated sources. Units
/// of two directories then refuse each other, although Cargo finds every one of them fresh.
/// Units of one directory fit together, and whatever Cargo compiles beside them is newer, so
/// it also compiles the units that depend on it again.
fn fill(build: &CargoBuild, donors: &Donors, stop: &AtomicBool) -> io::Result<SeedOutcome> {
    let started = Instant::now();
    let folders = |target: &Path| -> Vec<PathBuf> {
        build.profiles.iter().map(|profile| target.join(profile).join(BUILD)).collect()
    };
    let filled = || folders(&build.target).iter().any(|folder| !package_folders(folder).is_empty());
    // A warm directory is the usual case and must cost next to nothing.
    if filled() {
        return Ok(SeedOutcome::NotCold);
    }
    let donors = donors.for_build(build);
    let Some(needed) = (if donors.is_empty() { None } else { build.packages() }) else {
        return Ok(SeedOutcome::NoDonor);
    };
    // The latest donor is first and wins a tie.
    let mut best: Option<(usize, &Donor, Vec<Vec<PathBuf>>)> = None;
    for donor in &donors {
        let offered: Vec<Vec<PathBuf>> = folders(&donor.target).iter()
            .map(|folder| {
                package_folders(folder).into_iter()
                    .filter(|path| {
                        path.file_name().and_then(|name| name.to_str()).is_some_and(|name| needed.contains(name))
                    })
                    .collect()
            })
            .collect();
        let mut count = offered.iter().map(Vec::len).sum();
        if donor.same_selection {
            count *= SAME_SELECTION;
        }
        if count > best.as_ref().map_or(0, |(most, ..)| *most) {
            best = Some((count, donor, offered));
        }
    }
    let Some((_, donor, offered)) = best else { return Ok(SeedOutcome::NoDonor) };
    let mut locks = Vec::new();
    for profile in &build.profiles {
        let folder = build.target.join(profile);
        create_target(&build.target, &folder)?;
        let Some(held) = lock(&folder)? else { return Ok(SeedOutcome::NotCold) };
        locks.push(held);
    }
    // Another build may have come and gone before the locks were ours.
    if filled() {
        return Ok(SeedOutcome::NotCold);
    }
    let mut report = SeedReport {
        target: build.target.clone(),
        donor: donor.target.clone(),
        ..SeedReport::default()
    };
    for (packages, folder) in offered.iter().zip(folders(&build.target)) {
        let (units, moved, finished) =
            copy_packages(packages, &folder, &build.cargo_home, started + TIME_LIMIT, stop);
        report.units += units;
        report.linked_bytes += moved.linked_bytes;
        report.copied_bytes += moved.copied_bytes;
        report.stopped_early |= !finished;
    }
    drop(locks);
    report.elapsed_ms = started.elapsed().as_millis();
    Ok(if report.units == 0 { SeedOutcome::NoDonor } else { SeedOutcome::Seeded(report) })
}

fn package_folders(build: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(build).into_iter().flatten().flatten().map(|entry| entry.path()).collect()
}
/// Cargo marks a target directory as a cache only when it creates the directory itself.
fn create_target(target: &Path, folder: &Path) -> io::Result<()> {
    let new = !target.exists();
    std::fs::create_dir_all(folder)?;
    if new {
        std::fs::write(target.join(CACHE_TAG), CACHE_TAG_TEXT)?;
    }
    Ok(())
}

/// Keeps Cargo out while units arrive. `None` when it is already at work there.
fn lock(folder: &Path) -> io::Result<Option<Vec<File>>> {
    let mut held = Vec::new();
    for name in LOCKS {
        let file = File::options().read(true).write(true).create(true).truncate(false)
            .open(folder.join(name))?;
        match file.try_lock() {
            Ok(()) => held.push(file),
            Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(Some(held))
}

fn copy_packages(
    packages: &[PathBuf],
    destination: &Path,
    cargo_home: &Path,
    deadline: Instant,
    stop: &AtomicBool,
) -> (usize, Moved, bool) {
    let next = AtomicUsize::new(0);
    let total = Mutex::new((0, Moved::default()));
    let workers = std::thread::available_parallelism().map_or(1, usize::from).min(MAX_WORKERS);
    std::thread::scope(|scope| {
        let worker = || {
            while Instant::now() < deadline && !stop.load(Ordering::Relaxed) {
                let Some(package) = packages.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                // One package that cannot be read costs its own compilation, nothing else.
                let (units, moved) = copy_package(package, destination, cargo_home).unwrap_or_default();
                let mut total = total.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                total.0 += units;
                total.1.linked_bytes += moved.linked_bytes;
                total.1.copied_bytes += moved.copied_bytes;
            }
        };
        for _ in 1..workers {
            scope.spawn(worker);
        }
        worker();
    });
    let (units, moved) = total.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
    (units, moved, next.into_inner() >= packages.len())
}

fn copy_package(package: &Path, destination: &Path, cargo_home: &Path) -> io::Result<(usize, Moved)> {
    let units: Vec<Unit> = std::fs::read_dir(package)?.flatten().map(|entry| Unit(entry.path())).collect();
    let origins: HashSet<bool> = units.iter().filter_map(|unit| unit.is_published(cargo_home)).collect();
    // One name can cover a local and a published package. Then neither is offered.
    if origins != HashSet::from([true]) {
        return Ok((0, Moved::default()));
    }
    let mut total = (0, Moved::default());
    for unit in units {
        let (Some(name), Some(hash)) = (package.file_name(), unit.0.file_name()) else { continue };
        let place = destination.join(name).join(hash);
        if place.exists() {
            continue;
        }
        // One unit that cannot be copied does not hold back the others of its package.
        if let Ok(Some(moved)) = unit.copy_to(&place) {
            total.0 += 1;
            total.1.linked_bytes += moved.linked_bytes;
            total.1.copied_bytes += moved.copied_bytes;
        }
    }
    Ok(total)
}
