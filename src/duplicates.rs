//! Hashing local files and asking the server which ones it already has
//! (`POST /assets/bulk-upload-check`). Hashing and checking overlap: each batch of up to 5000
//! files is sent as soon as all of its files are hashed.

use std::collections::HashSet;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, MutexGuard};
use std::thread;

use indicatif::{MultiProgress, ProgressBar};

use crate::api::{BulkCheckItem, BulkCheckResult, Client};
use crate::cli::UploadOptions;
use crate::error::{Error, Result, node_io_error};
use crate::hash::sha1_file;
use crate::hash_cache::{HashCache, Stamp};
use crate::output::{self, Asset, Reject, byte_size, s};
use crate::pathutil;
use crate::queue::{self, ATTEMPTS};
use crate::signal;

/// Files are checked against the server in batches of this many checksums.
const BATCH_SIZE: usize = 5000;

type Checksum = std::result::Result<String, String>;

/// The server's verdict on the checked files, in response order.
#[derive(Debug, Default)]
pub struct Verdict {
    pub new_files: Vec<String>,
    /// Files the server already has.
    pub duplicates: Vec<Asset>,
    /// Those of `duplicates` whose copy on the server is in the trash, soon to be gone.
    pub trashed: HashSet<String>,
    /// Files turned down for another reason, so the server does not have them.
    pub rejects: Vec<Reject>,
}

fn classify(requested: &[BulkCheckItem], results: Vec<BulkCheckResult>) -> Verdict {
    let requested: HashSet<&str> = requested.iter().map(|item| item.id.as_str()).collect();
    let mut outcome = Verdict::default();
    for result in results {
        if !requested.contains(result.id.as_str()) {
            eprintln!("Ignoring unexpected file in bulk upload check response: {}", result.id);
            continue;
        }
        if result.action == "accept" {
            outcome.new_files.push(result.id);
        } else if result.reason.as_deref() != Some("duplicate") || result.asset_id.is_none() {
            // Only what the server says it has, and names, may count as a duplicate: those can be deleted here.
            outcome.rejects.push(Reject {
                filepath: result.id,
                reason: result.reason.unwrap_or_else(|| "no reason given".to_string()),
            });
        } else {
            if result.is_trashed == Some(true) {
                outcome.trashed.insert(result.id.clone());
            }
            outcome.duplicates.push(Asset {
                id: result.asset_id,
                filepath: result.id,
            });
        }
    }
    outcome
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// State shared by the hashing and checking threads.
struct Pipeline<'a> {
    client: &'a Client,
    files: &'a [String],
    sizes: &'a [u64],
    /// The hashing and duplicate-check progress bars, when shown.
    bars: Option<(ProgressBar, ProgressBar)>,
    next_file: AtomicUsize,
    checksums: Vec<Mutex<Option<Checksum>>>,
    unhashed_per_batch: Vec<Mutex<usize>>,
    outcomes: Vec<Mutex<Option<Verdict>>>,
    /// Checksums of earlier runs, with `--hash-cache`.
    cache: Option<Mutex<HashCache>>,
    /// Whether those may stand in for reading a file.
    trusts_cache: bool,
    has_failed_batch: AtomicBool,
}

impl<'a> Pipeline<'a> {
    fn new(
        client: &'a Client,
        files: &'a [String],
        sizes: &'a [u64],
        bars: Option<(ProgressBar, ProgressBar)>,
    ) -> Self {
        let batch_count = files.len().div_ceil(BATCH_SIZE);
        let pipeline = Pipeline {
            client,
            files,
            sizes,
            bars,
            next_file: AtomicUsize::new(0),
            checksums: files.iter().map(|_| Mutex::new(None)).collect(),
            unhashed_per_batch: Vec::new(),
            outcomes: (0..batch_count).map(|_| Mutex::new(None)).collect(),
            cache: None,
            trusts_cache: false,
            has_failed_batch: AtomicBool::new(false),
        };
        let unhashed_per_batch = (0..batch_count)
            .map(|batch| Mutex::new(pipeline.batch_range(batch).len()))
            .collect();
        Pipeline {
            unhashed_per_batch,
            ..pipeline
        }
    }

    fn batch_range(&self, batch: usize) -> Range<usize> {
        batch * BATCH_SIZE..self.files.len().min((batch + 1) * BATCH_SIZE)
    }

    /// The checksum of a file: the one kept from an earlier run while the file is unchanged.
    fn checksum(&self, path: &str) -> io::Result<String> {
        let Some(cache) = &self.cache else {
            return sha1_file(Path::new(path));
        };
        let absolute = pathutil::resolve(&pathutil::current_dir(), path);
        let before = Stamp::of(&std::fs::metadata(path)?);
        if self.trusts_cache
            && let Some(checksum) = lock(cache).get(&absolute, before)
        {
            return Ok(checksum);
        }
        let checksum = sha1_file(Path::new(path))?;
        let after = Stamp::of(&std::fs::metadata(path)?);
        lock(cache).put(&absolute, before, after, &checksum);
        Ok(checksum)
    }

    /// Hashes files until none are left, announcing each batch whose files are all hashed.
    fn hash_files(&self, completed_batches: Sender<usize>) {
        loop {
            let index = self.next_file.fetch_add(1, Ordering::SeqCst);
            let Some(path) = self.files.get(index) else { break };
            let checksum = queue::run_with_retries(path, ATTEMPTS, &|path: &String| {
                self.checksum(path).map_err(|error| node_io_error(&error, "open", path))
            });
            if checksum.is_ok()
                && let Some((hash_bar, _)) = &self.bars
            {
                hash_bar.inc(self.sizes[index]);
            }
            *lock(&self.checksums[index]) = Some(checksum);

            let batch = index / BATCH_SIZE;
            let mut unhashed = lock(&self.unhashed_per_batch[batch]);
            *unhashed -= 1;
            if *unhashed == 0 {
                let _ = completed_batches.send(batch);
            }
        }
    }

    /// Sends completed batches to the server until the hashers are done.
    fn check_batches(&self, completed_batches: &Mutex<Receiver<usize>>) {
        loop {
            let next = lock(completed_batches).recv();
            match next {
                Ok(batch) => self.check_batch(batch),
                Err(_) => break,
            }
        }
    }

    fn check_batch(&self, batch: usize) {
        let hashed: Vec<(usize, BulkCheckItem)> = self
            .batch_range(batch)
            .filter_map(|index| {
                let checksum = lock(&self.checksums[index]).as_ref()?.as_ref().ok()?.clone();
                Some((
                    index,
                    BulkCheckItem {
                        id: self.files[index].clone(),
                        checksum,
                    },
                ))
            })
            .collect();
        if hashed.is_empty() {
            return;
        }
        let items: Vec<BulkCheckItem> = hashed.iter().map(|(_, item)| item.clone()).collect();
        let response = queue::run_with_retries(&items, ATTEMPTS, &|items: &Vec<BulkCheckItem>| {
            self.client.check_bulk_upload(items).map_err(|error| error.to_string())
        });
        // Like the original, a batch that fails every attempt is left out; unlike it, not silently.
        let results = match response {
            Ok(results) => results,
            Err(error) => {
                let message = format!(
                    "Failed to check {} file{}, not uploading them",
                    items.len(),
                    s(items.len())
                );
                self.print_error(&format!("{message} - {error}"));
                return;
            }
        };
        *lock(&self.outcomes[batch]) = Some(classify(&items, results));
        if let Some((_, check_bar)) = &self.bars {
            check_bar.inc(hashed.iter().map(|(index, _)| self.sizes[*index]).sum());
        }
    }

    /// Prints a line without breaking the progress bars.
    fn print_error(&self, text: &str) {
        match &self.bars {
            Some((hash_bar, _)) => hash_bar.suspend(|| eprintln!("{text}")),
            None => eprintln!("{text}"),
        }
        self.has_failed_batch.store(true, Ordering::SeqCst);
    }

    /// Runs the hashing and checking threads to completion.
    fn run(&self, concurrency: usize) {
        let (sender, receiver) = mpsc::channel::<usize>();
        let receiver = Mutex::new(receiver);
        thread::scope(|scope| {
            for _ in 0..concurrency.min(self.outcomes.len()) {
                scope.spawn(|| self.check_batches(&receiver));
            }
            for _ in 0..concurrency.min(self.files.len()) {
                let sender = sender.clone();
                scope.spawn(move || self.hash_files(sender));
            }
            drop(sender);
        });
    }

    /// The verdict in batch order, plus the files that could not be hashed.
    fn into_results(self) -> (Verdict, Vec<(String, String)>) {
        let mut verdict = Verdict::default();
        for outcome in self
            .outcomes
            .into_iter()
            .filter_map(|slot| slot.into_inner().ok().flatten())
        {
            verdict.new_files.extend(outcome.new_files);
            verdict.duplicates.extend(outcome.duplicates);
            verdict.trashed.extend(outcome.trashed);
            verdict.rejects.extend(outcome.rejects);
        }
        let failures = self
            .files
            .iter()
            .zip(self.checksums)
            .filter_map(|(path, slot)| match slot.into_inner().ok().flatten() {
                Some(Err(error)) => Some((path.clone(), error)),
                _ => None,
            })
            .collect();
        (verdict, failures)
    }
}

/// Splits `files` into new files and duplicates, printing the original's summary lines.
pub fn check_for_duplicates(client: &Client, files: Vec<String>, options: &UploadOptions) -> Result<Verdict> {
    if options.skip_hash {
        println!("Skipping hash check, assuming all files are new");
        return Ok(Verdict {
            new_files: files,
            ..Verdict::default()
        });
    }

    let sizes: Vec<u64> = files.iter().map(|path| fs_size(path)).collect::<Result<_>>()?;
    let total_size: u64 = sizes.iter().sum();
    let multi = MultiProgress::new();
    let bars = if options.progress {
        signal::exit_on_interrupt(false);
        let hash_bar = multi.add(output::bytes_bar("Hashing files          ", total_size));
        let check_bar = multi.add(output::bytes_bar("Checking for duplicates", total_size));
        Some((hash_bar, check_bar))
    } else {
        println!("Received {} files ({}), hashing...", files.len(), byte_size(total_size));
        None
    };

    let mut pipeline = Pipeline::new(client, &files, &sizes, bars);
    if options.hash_cache {
        pipeline.cache = HashCache::open().map(Mutex::new);
        // Files about to be deleted here are always read: only what they hold now counts.
        pipeline.trusts_cache = !options.delete_duplicates;
    }
    pipeline.run(options.concurrency.max(1));
    if let Some((hash_bar, check_bar)) = &pipeline.bars {
        hash_bar.abandon();
        check_bar.abandon();
    }
    if let Some(cache) = &pipeline.cache {
        lock(cache).save();
    }
    let has_failed_batch = pipeline.has_failed_batch.load(Ordering::SeqCst);
    let (verdict, failures) = pipeline.into_results();

    println!(
        "Found {} new files and {} duplicate{}",
        verdict.new_files.len(),
        verdict.duplicates.len(),
        s(verdict.duplicates.len())
    );
    output::print_failures("Failed to verify", "file", &failures);
    let rejected: Vec<(String, String)> = verdict
        .rejects
        .iter()
        .map(|reject| (reject.filepath.clone(), reject.reason.clone()))
        .collect();
    output::print_failures("The server does not take", "file", &rejected);
    if has_failed_batch {
        client.print_version_hint();
    }
    Ok(verdict)
}

fn fs_size(path: &str) -> Result<u64> {
    std::fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| Error::Fatal(node_io_error(&error, "stat", path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_bulk_check_results() {
        let ids = [
            "/new.jpg",
            "/have.jpg",
            "/trash.jpg",
            "/odd.xyz",
            "/unnamed.jpg",
            "/why.jpg",
        ];
        let requested: Vec<BulkCheckItem> = ids
            .iter()
            .map(|id| BulkCheckItem {
                id: id.to_string(),
                checksum: "1".to_string(),
            })
            .collect();
        let results: Vec<BulkCheckResult> = serde_json::from_str(
            r#"[
                {"id": "/new.jpg", "action": "accept"},
                {"id": "/have.jpg", "action": "reject", "reason": "duplicate", "assetId": "x", "isTrashed": false},
                {"id": "/trash.jpg", "action": "reject", "reason": "duplicate", "assetId": "y", "isTrashed": true},
                {"id": "/odd.xyz", "action": "reject", "reason": "unsupported-format"},
                {"id": "/unnamed.jpg", "action": "reject", "reason": "duplicate"},
                {"id": "/why.jpg", "action": "reject", "assetId": "z"},
                {"id": "/other.jpg", "action": "accept"}
            ]"#,
        )
        .expect("results");
        let verdict = classify(&requested, results);
        assert_eq!(verdict.new_files, vec!["/new.jpg"]);
        let duplicates: Vec<&str> = verdict.duplicates.iter().map(|asset| asset.filepath.as_str()).collect();
        assert_eq!(duplicates, vec!["/have.jpg", "/trash.jpg"]);
        assert_eq!(verdict.trashed, HashSet::from(["/trash.jpg".to_string()]));
        let rejects: Vec<&str> = verdict.rejects.iter().map(|reject| reject.filepath.as_str()).collect();
        assert_eq!(rejects, vec!["/odd.xyz", "/unnamed.jpg", "/why.jpg"]);
    }

    #[test]
    fn batches_cover_every_file_once() {
        let client = Client::new("http://127.0.0.1:9/api", "unused");
        let files: Vec<String> = (0..12_001).map(|index| format!("/f{index}.jpg")).collect();
        let sizes = vec![0; files.len()];
        let pipeline = Pipeline::new(&client, &files, &sizes, None);
        assert_eq!(pipeline.outcomes.len(), 3);
        assert_eq!(pipeline.batch_range(0), 0..5000);
        assert_eq!(pipeline.batch_range(2), 10_000..12_001);
        assert_eq!(*lock(&pipeline.unhashed_per_batch[2]), 2001);
    }
}
