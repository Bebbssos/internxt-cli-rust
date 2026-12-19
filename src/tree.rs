//! `tree`: print a folder subtree.
//!
//! The subtree is walked folder by folder — one paginated subfolder listing and
//! one paginated subfile listing per folder, a level at a time with a bounded
//! number of folders in flight. (It used to come from a single
//! `GET /folders/{uuid}/tree` request, but the backend retired that endpoint:
//! it now answers HTTP 410 `ENDPOINT_DEPRECATED` for every account.)
//!
//! Because every level costs requests, `--depth` stops the walk rather than
//! only trimming the output: folders at the cut are listed once more, just to
//! say what they hold (`[2 folders, 5 files]`), and nothing below them is
//! fetched. The totals then cover the levels that were walked.

use anyhow::{anyhow, Context, Result};
use futures_util::stream::{self, StreamExt};
use serde_json::{json, Value};
use std::fmt::Write as _;

use crate::auth;
use crate::drive_ops::human_file_size;
use crate::output;
use crate::paths::{self, Expect};
use crate::sync::value_size;
use internxt_core::api::DriveApi;
use internxt_core::models::FolderStats;

/// How many folders to list at once. Same order as the other metadata
/// fan-outs in the CLI (`du --children`): enough to hide latency, not enough
/// to look like a scrape.
const MAX_CONCURRENT_LISTINGS: usize = 8;

/// One file as the tree shows it.
struct FileEntry {
    uuid: String,
    /// `plainName` + `.type`, like every other file listing in the CLI.
    name: String,
    plain_name: Option<String>,
    file_type: Option<String>,
    size: u64,
}

/// One folder of the walked subtree. Folders live in a flat arena and refer
/// to their subfolders by index, so the walk can fill a level in place.
struct Folder {
    uuid: String,
    name: String,
    /// Arena indices of the subfolders. Empty for a folder at the depth cut.
    folders: Vec<usize>,
    files: Vec<FileEntry>,
    /// For a folder at the depth cut: how many subfolders and files it holds
    /// (it was listed, but its contents are not part of the tree).
    hidden: Option<(usize, usize)>,
}

/// Display name of a folder listing entry: the plain name, falling back to the
/// encrypted one only so an odd record still prints something identifiable.
fn folder_name(v: &Value, uuid: &str) -> String {
    let field = |k: &str| v.get(k).and_then(|s| s.as_str()).filter(|s| !s.is_empty());
    field("plainName")
        .or_else(|| field("name"))
        .unwrap_or(uuid)
        .to_string()
}

fn file_entry(v: &Value) -> Option<FileEntry> {
    let field = |k: &str| v.get(k).and_then(|s| s.as_str()).map(str::to_string);
    let uuid = field("uuid").filter(|u| !u.is_empty())?;
    let plain_name = field("plainName");
    let file_type = field("type");
    let plain = plain_name
        .clone()
        .filter(|p| !p.is_empty())
        .or_else(|| field("name"))
        .unwrap_or_default();
    Some(FileEntry {
        uuid,
        name: paths::join_file_name(&plain, file_type.as_deref().unwrap_or("")),
        plain_name,
        file_type,
        size: v.get("size").map(value_size).unwrap_or(0),
    })
}

/// Both listings of one folder: `(subfolders as (uuid, name), files)`. Core's
/// cursor listings already drop trashed/removed items.
async fn list_folder(
    api: &DriveApi,
    token: &str,
    uuid: &str,
) -> Result<(Vec<(String, String)>, Vec<FileEntry>)> {
    let (folders, files) = tokio::try_join!(
        api.list_folder_subfolders(token, uuid),
        api.list_folder_subfiles(token, uuid),
    )?;
    let folders = folders
        .iter()
        .filter_map(|v| {
            let uuid = v.get("uuid").and_then(|s| s.as_str()).filter(|s| !s.is_empty())?;
            Some((uuid.to_string(), folder_name(v, uuid)))
        })
        .collect();
    Ok((folders, files.iter().filter_map(file_entry).collect()))
}

/// Walk the subtree under `root_uuid` a level at a time. `depth` is how many
/// levels below the root to walk (`None` = all); the folders at the cut are
/// listed only for their [`Folder::hidden`] counts. Index 0 is the root.
async fn walk(
    api: &DriveApi,
    token: &str,
    root_uuid: &str,
    root_name: String,
    depth: Option<u32>,
) -> Result<Vec<Folder>> {
    let mut arena = vec![Folder {
        uuid: root_uuid.to_string(),
        name: root_name,
        folders: Vec::new(),
        files: Vec::new(),
        hidden: None,
    }];
    // (arena index, levels still allowed below it).
    let mut frontier: Vec<(usize, Option<u32>)> = vec![(0, depth)];
    while !frontier.is_empty() {
        let listed: Vec<_> = stream::iter(frontier.drain(..).map(|(idx, remaining)| {
            let uuid = arena[idx].uuid.clone();
            async move { (idx, remaining, list_folder(api, token, &uuid).await) }
        }))
        .buffer_unordered(MAX_CONCURRENT_LISTINGS)
        .collect()
        .await;
        for (idx, remaining, result) in listed {
            let (subfolders, files) = result?;
            if remaining == Some(0) {
                arena[idx].hidden = Some((subfolders.len(), files.len()));
                continue;
            }
            arena[idx].files = files;
            for (uuid, name) in subfolders {
                let child = arena.len();
                arena.push(Folder { uuid, name, folders: Vec::new(), files: Vec::new(), hidden: None });
                arena[idx].folders.push(child);
                frontier.push((child, remaining.map(|r| r - 1)));
            }
        }
    }
    Ok(arena)
}

fn sorted_folders(arena: &[Folder], idx: usize) -> Vec<usize> {
    let mut out = arena[idx].folders.clone();
    out.sort_by_key(|&c| arena[c].name.to_lowercase());
    out
}

fn sorted_files(folder: &Folder) -> Vec<&FileEntry> {
    let mut out: Vec<&FileEntry> = folder.files.iter().collect();
    out.sort_by_key(|f| f.name.to_lowercase());
    out
}

/// Totals of what was walked below `idx`: subfolders (including the ones at
/// the depth cut), files and their summed size. A cut folder's own contents
/// were never walked and are not counted.
fn totals(arena: &[Folder], idx: usize) -> (usize, usize, u64) {
    let node = &arena[idx];
    let mut folders = 0usize;
    let mut files = node.files.len();
    let mut size: u64 = node.files.iter().map(|f| f.size).sum();
    for &child in &node.folders {
        let (cf, cfi, cs) = totals(arena, child);
        folders += 1 + cf;
        files += cfi;
        size += cs;
    }
    (folders, files, size)
}

/// `" [2 folders, 5 files]"` — what a `--depth` cut hides below a folder.
/// Empty when there is nothing to hide (or the folder isn't at the cut).
fn hidden_suffix(folder: &Folder, folders_only: bool) -> String {
    let Some((folders, files)) = folder.hidden else {
        return String::new();
    };
    let files = if folders_only { 0 } else { files };
    let mut parts = Vec::new();
    if folders > 0 {
        parts.push(format!("{folders} folder{}", if folders == 1 { "" } else { "s" }));
    }
    if files > 0 {
        parts.push(format!("{files} file{}", if files == 1 { "" } else { "s" }));
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(" [{}]", parts.join(", "))
    }
}

/// Render options carried through the recursive render.
struct Render {
    /// Omit files entirely.
    folders_only: bool,
    /// Append each file's size to its line.
    extended: bool,
}

/// Write the children of `idx`, prefixed for the box-drawing gutter.
fn write_children(out: &mut String, arena: &[Folder], idx: usize, prefix: &str, opts: &Render) {
    let folders = sorted_folders(arena, idx);
    let files = if opts.folders_only { Vec::new() } else { sorted_files(&arena[idx]) };
    let total = folders.len() + files.len();

    for (i, &child) in folders.iter().enumerate() {
        let last = i + 1 == total;
        let branch = if last { "└── " } else { "├── " };
        let suffix = hidden_suffix(&arena[child], opts.folders_only);
        let _ = writeln!(out, "{prefix}{branch}{}{suffix}", arena[child].name);
        if arena[child].hidden.is_none() {
            let gutter = if last { "    " } else { "│   " };
            write_children(out, arena, child, &format!("{prefix}{gutter}"), opts);
        }
    }

    for (i, f) in files.iter().enumerate() {
        let last = folders.len() + i + 1 == total;
        let branch = if last { "└── " } else { "├── " };
        let size = if opts.extended {
            format!("  ({})", human_file_size(f.size as f64))
        } else {
            String::new()
        };
        let _ = writeln!(out, "{prefix}{branch}{}{size}", f.name);
    }
}

/// One folder as JSON, honouring `--depth` / `--folders-only` so the machine
/// output shows exactly what the human output does.
fn node_json(arena: &[Folder], idx: usize, opts: &Render) -> Value {
    let node = &arena[idx];
    let mut obj = json!({
        "uuid": node.uuid,
        "name": node.name,
        "type": "folder",
    });
    if let Some((folders, files)) = node.hidden {
        let files = if opts.folders_only { 0 } else { files };
        if folders > 0 || files > 0 {
            obj["truncated"] = json!(true);
        }
        return obj;
    }
    obj["folders"] = Value::Array(
        sorted_folders(arena, idx)
            .into_iter()
            .map(|c| node_json(arena, c, opts))
            .collect(),
    );
    if !opts.folders_only {
        obj["files"] = Value::Array(
            sorted_files(node)
                .iter()
                .map(|f| {
                    json!({
                        "uuid": f.uuid,
                        "name": f.name,
                        "plainName": f.plain_name,
                        "type": f.file_type,
                        "size": f.size,
                    })
                })
                .collect(),
        );
    }
    obj
}

/// `tree`: print the subtree under `folder` (a path or a uuid; default root).
pub async fn tree(
    folder: Option<&str>,
    depth: Option<u32>,
    folders_only: bool,
    extended: bool,
    stats: bool,
) -> Result<()> {
    let creds = auth::get_auth_details().await?;
    let api = DriveApi::for_credentials(&creds);
    let token = &creds.token;

    // `//` and `//backups` are groupings, not folders — they have no uuid, so
    // there is no single subtree to walk.
    if paths::virtual_node_for(folder).is_some() {
        return Err(anyhow!(
            "'{}' is a grouping, not a folder — it has no subtree of its own. Use `ixr tree //drive` or `ixr tree //backups/<device>`.",
            folder.unwrap_or_default().trim()
        ));
    }

    let (id, path) = paths::split_id_or_path(folder);
    let uuid = paths::resolve_opt(&api, token, creds.root_folder(), id, path, Expect::Folder)
        .await?
        .unwrap_or_else(|| creds.root_folder().to_string());

    // The folder's own name (for the JSON root node and the uuid label). This
    // also checks that a uuid taken straight from the argument is a folder at
    // all — `resolve_opt` only validates what it resolved from a path.
    let root_name = match api.get_folder_meta(token, &uuid).await {
        Ok(meta) => folder_name(&meta, &uuid),
        Err(e) => {
            if id.is_some() && api.get_file_meta_value(token, &uuid).await.is_ok() {
                return Err(anyhow!("'{uuid}' is a file, not a folder"));
            }
            return Err(e).context(format!("No such folder with id: {uuid}"));
        }
    };

    // Label the root line with what the user asked for: their path verbatim, the
    // folder's own name when they gave a uuid, and `/` for the implicit root.
    let label = match (path.map(str::trim).filter(|p| !p.is_empty()), id) {
        (Some(p), _) => p.to_string(),
        (None, Some(_)) => root_name.clone(),
        (None, None) => "/".to_string(),
    };

    let arena = walk(&api, token, &uuid, root_name, depth)
        .await
        .context("Could not walk the folder tree")?;
    let (folder_count, file_count, size) = totals(&arena, 0);
    let opts = Render { folders_only, extended };

    let mut human = String::new();
    let root_suffix = hidden_suffix(&arena[0], folders_only);
    let _ = writeln!(human, "{label}{root_suffix}");
    if arena[0].hidden.is_none() {
        write_children(&mut human, &arena, 0, "", &opts);
    }
    // Whether the depth cut left anything unwalked — so the totals are partial.
    // Independent of `--folders-only`: files below the cut are missing from
    // the totals even when they wouldn't have been printed.
    let truncated = arena.iter().any(|f| matches!(f.hidden, Some((d, n)) if d + n > 0));

    let _ = writeln!(
        human,
        "\n{folder_count} folder{}, {file_count} file{}, {}",
        if folder_count == 1 { "" } else { "s" },
        if file_count == 1 { "" } else { "s" },
        human_file_size(size as f64),
    );
    if truncated {
        let d = depth.unwrap_or(0);
        let _ = writeln!(
            human,
            "(showing {d} level{}; nothing deeper was fetched, so the totals above cover only the levels shown)",
            if d == 1 { "" } else { "s" }
        );
    }

    // `--stats` is a second request: the server's own count for the whole
    // subtree, as a cross-check. The endpoint estimates for large folders and
    // says so via its two `*Exact` flags. Disagreement is only worth flagging
    // when the walk covered the whole subtree.
    let stats = if stats {
        let s: FolderStats = api.get_folder_stats(token, &uuid).await?;
        let exact = |v: bool| if v { "" } else { " (estimate)" };
        let _ = writeln!(
            human,
            "Stats endpoint: {} file{}{}, {}{}",
            s.file_count,
            if s.file_count == 1 { "" } else { "s" },
            exact(s.is_file_count_exact),
            human_file_size(s.total_size as f64),
            exact(s.is_total_size_exact),
        );
        let mut notes = Vec::new();
        if !truncated && s.file_count != file_count as u64 {
            notes.push(format!("{} vs {file_count} files", s.file_count));
        }
        if !truncated && s.total_size != size {
            notes.push(format!(
                "{} vs {}",
                human_file_size(s.total_size as f64),
                human_file_size(size as f64)
            ));
        }
        if !notes.is_empty() {
            let _ = writeln!(
                human,
                "Note: the stats endpoint disagrees with the tree ({}); \
                 its numbers are estimates unless marked exact",
                notes.join(", ")
            );
        }
        Some(s)
    } else {
        None
    };

    let mut payload = json!({
        "success": true,
        "root": label,
        "tree": node_json(&arena, 0, &opts),
        "totals": { "folders": folder_count, "files": file_count, "size": size },
        "truncated": truncated,
    });
    if let Some(s) = stats {
        payload["stats"] = json!({
            "fileCount": s.file_count,
            "totalSize": s.total_size,
            "isFileCountExact": s.is_file_count_exact,
            "isTotalSizeExact": s.is_total_size_exact,
        });
    }
    output::emit(human.trim_end(), payload);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str, folders: Vec<usize>, files: &[(&str, u64)], hidden: Option<(usize, usize)>) -> Folder {
        Folder {
            uuid: format!("{name}-uuid"),
            name: name.to_string(),
            folders,
            files: files
                .iter()
                .map(|(n, s)| FileEntry {
                    uuid: format!("{n}-uuid"),
                    name: n.to_string(),
                    plain_name: None,
                    file_type: None,
                    size: *s,
                })
                .collect(),
            hidden,
        }
    }

    #[test]
    fn renders_sorted_with_gutters_and_cut_counts() {
        // root ── b/ (cut: 2 folders, 1 file), A/ (x.txt), top.bin; c/ empty.
        let arena = vec![
            folder("root", vec![1, 2, 3], &[("top.bin", 10)], None),
            folder("b", vec![], &[], Some((2, 1))),
            folder("A", vec![], &[("x.txt", 5)], None),
            folder("c", vec![], &[], Some((0, 0))),
        ];
        let opts = Render { folders_only: false, extended: true };
        let mut out = String::new();
        write_children(&mut out, &arena, 0, "", &opts);
        assert_eq!(
            out,
            "├── A\n│   └── x.txt  (5 B)\n├── b [2 folders, 1 file]\n├── c\n└── top.bin  (10 B)\n"
        );
        assert_eq!(totals(&arena, 0), (3, 2, 15));

        let j = node_json(&arena, 0, &Render { folders_only: true, extended: false });
        assert!(j.get("files").is_none());
        let names: Vec<&str> = j["folders"].as_array().unwrap().iter().map(|f| f["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["A", "b", "c"]);
        assert_eq!(j["folders"][1]["truncated"], json!(true));
        assert!(j["folders"][2].get("truncated").is_none());
    }

    #[test]
    fn file_entries_join_plain_name_and_type_like_other_listings() {
        let e = file_entry(&json!({ "uuid": "u", "plainName": "notes", "type": "", "size": "7" })).unwrap();
        assert_eq!((e.name.as_str(), e.size), ("notes", 7));
        let e = file_entry(&json!({ "uuid": "u", "plainName": "r", "type": "pdf", "size": 3 })).unwrap();
        assert_eq!(e.name, "r.pdf");
        assert!(file_entry(&json!({ "plainName": "no-uuid" })).is_none());
    }
}
