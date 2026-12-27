//! `--album` (one album per parent folder name) and `--album-name`.

use std::collections::HashMap;
use std::path::Path;
use std::thread;

use crate::api::{Album, ApiError, Client};
use crate::auth::fatal_api_error;
use crate::cli::{AlbumBy, UploadOptions};
use crate::error::Result;
use crate::ignore::is_dynamic;
use crate::output::{self, Asset, s};
use crate::pathutil;

/// How files get their album.
pub struct Naming<'a> {
    /// `--album-name`: one album for everything.
    fixed: Option<&'a str>,
    by: AlbumBy,
    /// The folders given on the command line, absolute.
    roots: Vec<String>,
}

impl<'a> Naming<'a> {
    fn new(options: &'a UploadOptions) -> Self {
        let cwd = pathutil::current_dir();
        // A glob starts at its last folder without wildcards.
        let root = |path: &String| {
            if Path::new(path).exists() {
                return pathutil::resolve(&cwd, path);
            }
            let fixed: Vec<&str> = path.split('/').take_while(|segment| !is_dynamic(segment)).collect();
            pathutil::resolve(&cwd, &format!("{}/", fixed.join("/")))
        };
        Naming {
            fixed: options.album_name.as_deref(),
            by: options.album_by,
            roots: options.paths.iter().map(root).collect(),
        }
    }

    /// The folders between the given folder and the file, topmost first.
    fn folders_below_root(&self, filepath: &str) -> Vec<String> {
        let absolute = pathutil::resolve(&pathutil::current_dir(), filepath);
        let folder = pathutil::dirname(&absolute);
        let below = self
            .roots
            .iter()
            .filter_map(|root| match root.as_str() {
                "/" => folder.strip_prefix('/'),
                root => folder.strip_prefix(root)?.strip_prefix('/'),
            })
            .min_by_key(|below| below.len()); // the closest of the given folders
        below
            .unwrap_or_default()
            .split('/')
            .filter(|name| !name.is_empty())
            .map(str::to_string)
            .collect()
    }

    /// The album an asset belongs to: `--album-name`, or one named after its folders.
    fn album(&self, filepath: &str) -> String {
        if let Some(name) = self.fixed {
            return name.to_string();
        }
        let folders = match self.by {
            AlbumBy::Folder => Vec::new(),
            AlbumBy::Path | AlbumBy::Top => self.folders_below_root(filepath),
        };
        match (self.by, folders.first()) {
            (AlbumBy::Path, Some(_)) => folders.join("/"),
            (AlbumBy::Top, Some(top)) => top.clone(),
            // By folder; also for a file right in the given folder.
            (AlbumBy::Folder, _) => pathutil::basename(&pathutil::dirname(filepath)),
            _ => pathutil::basename(&pathutil::dirname(&pathutil::resolve(
                &pathutil::current_dir(),
                filepath,
            ))),
        }
    }
}

/// Album names that do not exist yet, in first-seen order.
fn missing_albums(assets: &[Asset], existing: &HashMap<String, String>, naming: &Naming) -> Vec<String> {
    let mut missing: Vec<String> = Vec::new();
    for asset in assets {
        let name = naming.album(&asset.filepath);
        if !name.is_empty() && !existing.contains_key(&name) && !missing.contains(&name) {
            missing.push(name);
        }
    }
    missing
}

/// Asset ids grouped by album id, albums in first-seen order.
fn group_by_album(assets: &[Asset], existing: &HashMap<String, String>, naming: &Naming) -> Vec<(String, Vec<String>)> {
    let mut groups: Vec<(String, Vec<String>)> = Vec::new();
    for asset in assets {
        let name = naming.album(&asset.filepath);
        let (Some(album_id), Some(asset_id)) = (existing.get(&name), &asset.id) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        match groups.iter_mut().find(|(id, _)| id == album_id) {
            Some((_, ids)) => ids.push(asset_id.clone()),
            None => groups.push((album_id.clone(), vec![asset_id.clone()])),
        }
    }
    groups
}

pub fn update_albums(client: &Client, assets: &[Asset], options: &UploadOptions) -> Result<()> {
    if !options.album && options.album_name.is_none() {
        return Ok(());
    }
    let naming = Naming::new(options);
    let albums = client
        .get_all_albums()
        .map_err(|error| fatal_api_error(&error, "Failed to load albums"))?;
    let mut existing: HashMap<String, String> = albums.into_iter().map(|album| (album.album_name, album.id)).collect();
    let new_albums = missing_albums(assets, &existing, &naming);

    if options.dry_run {
        println!(
            "Would have created {} new album{}",
            new_albums.len(),
            s(new_albums.len())
        );
        println!("Would have updated albums of {} asset{}", assets.len(), s(assets.len()));
        return Ok(());
    }

    let concurrency = options.concurrency.max(1);
    let bar = output::count_bar("Creating albums", "albums", new_albums.len() as u64);
    for names in new_albums.chunks(concurrency) {
        let created: Vec<std::result::Result<Album, ApiError>> = thread::scope(|scope| {
            let handles: Vec<_> = names
                .iter()
                .map(|name| scope.spawn(|| client.create_album(name)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err(ApiError::Transport("request thread panicked".to_string())))
                })
                .collect()
        });
        for album in created {
            let album = album.map_err(|error| {
                bar.abandon();
                fatal_api_error(&error, "Failed to create album")
            })?;
            existing.insert(album.album_name, album.id);
        }
        bar.inc(names.len() as u64);
    }
    bar.abandon();
    println!(
        "Successfully created {} new album{}",
        new_albums.len(),
        s(new_albums.len())
    );
    println!("Successfully updated {} asset{}", assets.len(), s(assets.len()));

    let bar = output::count_bar("Adding assets to albums", "assets", assets.len() as u64);
    let chunk_size = (1000 * concurrency).min(65_000);
    for (album_id, ids) in group_by_album(assets, &existing, &naming) {
        for chunk in ids.chunks(chunk_size) {
            client.add_assets_to_album(&album_id, chunk).map_err(|error| {
                bar.abandon();
                fatal_api_error(&error, "Failed to add assets to album")
            })?;
            bar.inc(chunk.len() as u64);
        }
    }
    bar.abandon();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset(id: &str, filepath: &str) -> Asset {
        Asset {
            id: Some(id.to_string()),
            filepath: filepath.to_string(),
        }
    }

    fn naming<'a>(by: AlbumBy, fixed: Option<&'a str>, roots: &[&str]) -> Naming<'a> {
        Naming {
            fixed,
            by,
            roots: roots.iter().map(|root| root.to_string()).collect(),
        }
    }

    #[test]
    fn album_name_is_the_parent_folder() {
        let by_folder = naming(AlbumBy::Folder, None, &["/photos"]);
        assert_eq!(by_folder.album("/photos/Holiday 2024/IMG_1.jpg"), "Holiday 2024");
        assert_eq!(by_folder.album("/IMG_1.jpg"), "");
        assert_eq!(by_folder.album("relative/dir/x.jpg"), "dir");
        assert_eq!(
            naming(AlbumBy::Folder, Some("Fixed"), &[]).album("/photos/a/x.jpg"),
            "Fixed"
        );
    }

    #[test]
    fn albums_named_after_folders_below_the_given_one() {
        let path = naming(AlbumBy::Path, None, &["/photos", "/photos/Phone", "/photo"]);
        assert_eq!(path.album("/photos/2024/Holiday/x.jpg"), "2024/Holiday");
        assert_eq!(path.album("/photos/2024/x.jpg"), "2024");
        assert_eq!(path.album("/photos/x.jpg"), "photos", "right in the given folder");
        assert_eq!(path.album("/photos/Phone/May/x.jpg"), "May", "the closest given folder");
        assert_eq!(path.album("/elsewhere/a/x.jpg"), "a", "a file given by itself");
        let top = naming(AlbumBy::Top, None, &["/photos"]);
        assert_eq!(top.album("/photos/2024/Holiday/Beach/x.jpg"), "2024");
        assert_eq!(top.album("/photos/x.jpg"), "photos");
        assert_eq!(naming(AlbumBy::Path, None, &["/"]).album("/a/b/x.jpg"), "a/b");
    }

    #[test]
    fn finds_missing_albums_and_groups_assets() {
        let assets = vec![
            asset("1", "/p/A/x.jpg"),
            asset("2", "/p/B/y.jpg"),
            asset("3", "/p/A/z.jpg"),
        ];
        let by_folder = naming(AlbumBy::Folder, None, &[]);
        let mut existing = HashMap::from([("B".to_string(), "album-b".to_string())]);
        assert_eq!(missing_albums(&assets, &existing, &by_folder), vec!["A"]);
        existing.insert("A".to_string(), "album-a".to_string());
        assert_eq!(
            group_by_album(&assets, &existing, &by_folder),
            vec![
                ("album-a".to_string(), vec!["1".to_string(), "3".to_string()]),
                ("album-b".to_string(), vec!["2".to_string()])
            ]
        );
    }
}
