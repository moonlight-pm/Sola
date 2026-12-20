//! Attachment selection and file writing for `solactl mail download`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::format_mail_id;
use crate::protocol::{MailAttachment, MailId, attachments};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentTarget {
    All,
    Index(usize),
    Name(String),
}

#[derive(Debug, Clone)]
pub struct DownloadPlan {
    pub target: AttachmentTarget,
    /// Explicit destination path (`None` defaults to `~/Downloads`).
    pub out: Option<PathBuf>,
    /// True when the caller explicitly wrote a trailing `/` on `--out`.
    pub out_is_dir_hint: bool,
    pub force: bool,
}

/// Write the selected attachment(s) of `id` to disk and return the call reply JSON.
pub fn save_attachments(
    id: &MailId,
    atts: &[MailAttachment],
    plan: &DownloadPlan,
) -> Result<Value, String> {
    if atts.is_empty() {
        return Err("message has no attachments".into());
    }

    let chosen: Vec<(usize, &MailAttachment)> = match &plan.target {
        AttachmentTarget::All => atts.iter().enumerate().collect(),
        AttachmentTarget::Index(i) => match atts.get(*i) {
            Some(att) => vec![(*i, att)],
            None => {
                return Err(format!(
                    "attachment index {i} out of range (message has {} attachment(s): 0..{})",
                    atts.len(),
                    atts.len()
                ));
            }
        },
        AttachmentTarget::Name(want) => {
            let found = atts
                .iter()
                .enumerate()
                .find(|(_, a)| a.filename == *want)
                .or_else(|| {
                    atts.iter()
                        .enumerate()
                        .find(|(_, a)| a.filename.eq_ignore_ascii_case(want))
                });
            match found {
                Some(pair) => vec![pair],
                None => {
                    let names: Vec<&str> = atts.iter().map(|a| a.filename.as_str()).collect();
                    return Err(format!(
                        "no attachment named {want:?} (available: {})",
                        names.join(", ")
                    ));
                }
            }
        }
    };

    let explicit_single = !matches!(plan.target, AttachmentTarget::All);
    let out = plan.out.clone().unwrap_or_else(attachments::downloads_dir);
    let as_dir = !explicit_single || plan.out.is_none() || plan.out_is_dir_hint || out.is_dir();

    let mut files = Vec::with_capacity(chosen.len());
    if as_dir {
        if out.exists() && !out.is_dir() {
            return Err(format!(
                "{} is a file, not a directory (pass --index or --name to save one attachment to a file path)",
                out.display()
            ));
        }
        std::fs::create_dir_all(&out)
            .map_err(|e| format!("can't create directory {}: {e}", out.display()))?;
        let mut used: HashSet<PathBuf> = HashSet::new();
        for (index, att) in chosen {
            let safe_name = attachments::sanitize_filename(&att.filename);
            let dest = unique_path_in_dir(&out, &safe_name, plan.force, &used);
            std::fs::write(&dest, att.bytes.as_ref())
                .map_err(|e| format!("can't write {}: {e}", dest.display()))?;
            used.insert(dest.clone());
            files.push(file_json(index, att, &dest));
        }
    } else {
        let (index, att) = chosen[0];
        if out.exists() && !plan.force {
            return Err(format!(
                "file already exists: {} (pass --force to overwrite)",
                out.display()
            ));
        }
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("can't create directory {}: {e}", parent.display()))?;
        }
        std::fs::write(&out, att.bytes.as_ref())
            .map_err(|e| format!("can't write {}: {e}", out.display()))?;
        files.push(file_json(index, att, &out));
    }

    let mut reply = serde_json::Map::new();
    reply.insert("id".into(), json!(format_mail_id(id)));
    if files.len() == 1 {
        if let Some(path) = files[0].get("path").cloned() {
            reply.insert("path".into(), path);
        }
    }
    if as_dir {
        reply.insert("dir".into(), json!(out.display().to_string()));
    }
    reply.insert("files".into(), Value::Array(files));
    Ok(Value::Object(reply))
}

fn file_json(index: usize, att: &MailAttachment, path: &Path) -> Value {
    json!({
        "index": index,
        "filename": att.filename,
        "mime": att.mime,
        "size": att.size,
        "human_size": attachments::human_size(att.size),
        "path": path.display().to_string(),
    })
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(dot) if dot > 0 && dot + 1 < name.len() => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    }
}

fn unique_path_in_dir(
    dir: &Path,
    filename: &str,
    force: bool,
    used: &HashSet<PathBuf>,
) -> PathBuf {
    let first = dir.join(filename);
    if !used.contains(&first) && (force || !first.exists()) {
        return first;
    }
    let (stem, ext) = split_stem_ext(filename);
    for n in 2u32.. {
        let cand = dir.join(format!("{stem}-{n}{ext}"));
        if !used.contains(&cand) && (force || !cand.exists()) {
            return cand;
        }
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sola-mail-dl-{}-{}-{n}",
            std::process::id(),
            tag
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn att(name: &str, mime: &str, data: &[u8]) -> MailAttachment {
        MailAttachment {
            filename: name.into(),
            mime: mime.into(),
            size: data.len() as u64,
            bytes: Arc::from(data),
        }
    }

    fn id() -> MailId {
        MailId::new("joshua@moonlight.pm", "INBOX", 42)
    }

    #[test]
    fn saves_all_to_dir_and_disambiguates_duplicate_names() {
        let dir = temp_dir("all");
        let atts = vec![
            att("photo.jpg", "image/jpeg", b"first"),
            att("photo.jpg", "image/jpeg", b"second"),
            att("README", "text/plain", b"hi"),
        ];
        let plan = DownloadPlan {
            target: AttachmentTarget::All,
            out: Some(dir.clone()),
            out_is_dir_hint: false,
            force: false,
        };
        let reply = save_attachments(&id(), &atts, &plan).unwrap();
        let files = reply["files"].as_array().unwrap();
        assert_eq!(files.len(), 3);
        assert_eq!(std::fs::read(dir.join("photo.jpg")).unwrap(), b"first");
        assert_eq!(std::fs::read(dir.join("photo-2.jpg")).unwrap(), b"second");
        assert_eq!(std::fs::read(dir.join("README")).unwrap(), b"hi");

        // Second run without --force avoids overwriting existing files.
        let reply2 = save_attachments(&id(), &atts, &plan).unwrap();
        assert_eq!(
            reply2["files"][0]["path"].as_str().unwrap(),
            dir.join("photo-3.jpg").to_str().unwrap()
        );
        assert_eq!(
            reply2["files"][2]["path"].as_str().unwrap(),
            dir.join("README-2").to_str().unwrap()
        );

        // With --force, existing files overwrite, while same-batch duplicates still stay distinct.
        let force_plan = DownloadPlan {
            force: true,
            ..plan
        };
        let reply3 = save_attachments(&id(), &atts, &force_plan).unwrap();
        assert_eq!(
            reply3["files"][0]["path"].as_str().unwrap(),
            dir.join("photo.jpg").to_str().unwrap()
        );
        assert_eq!(
            reply3["files"][1]["path"].as_str().unwrap(),
            dir.join("photo-2.jpg").to_str().unwrap()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_by_index_and_name_supports_file_path_and_overwrite_guard() {
        let dir = temp_dir("single");
        let target_file = dir.join("custom.pdf");
        let atts = vec![
            att("Invoice.PDF", "application/pdf", b"%PDF-1"),
            att("notes.txt", "text/plain", b"hello"),
        ];

        // Case-insensitive --name match to an explicit file path.
        let plan = DownloadPlan {
            target: AttachmentTarget::Name("invoice.pdf".into()),
            out: Some(target_file.clone()),
            out_is_dir_hint: false,
            force: false,
        };
        let reply = save_attachments(&id(), &atts, &plan).unwrap();
        assert_eq!(reply["path"], target_file.display().to_string());
        assert_eq!(std::fs::read(&target_file).unwrap(), b"%PDF-1");

        // Second save without --force refuses overwrite.
        let err = save_attachments(&id(), &atts, &plan).unwrap_err();
        assert!(err.contains("already exists"), "{err}");

        // --force overwrites.
        let by_idx = DownloadPlan {
            target: AttachmentTarget::Index(1),
            out: Some(target_file.clone()),
            out_is_dir_hint: false,
            force: true,
        };
        save_attachments(&id(), &atts, &by_idx).unwrap();
        assert_eq!(std::fs::read(&target_file).unwrap(), b"hello");

        // All-attachments mode rejects an existing regular file as --out.
        let bad_all = DownloadPlan {
            target: AttachmentTarget::All,
            out: Some(target_file.clone()),
            out_is_dir_hint: false,
            force: false,
        };
        assert!(
            save_attachments(&id(), &atts, &bad_all)
                .unwrap_err()
                .contains("not a directory")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_empty_and_out_of_range_and_missing_name() {
        let dir = temp_dir("errs");
        let plan = |target| DownloadPlan {
            target,
            out: Some(dir.clone()),
            out_is_dir_hint: false,
            force: false,
        };
        assert!(
            save_attachments(&id(), &[], &plan(AttachmentTarget::All))
                .unwrap_err()
                .contains("no attachments")
        );
        let atts = vec![att("a.txt", "text/plain", b"x")];
        assert!(
            save_attachments(&id(), &atts, &plan(AttachmentTarget::Index(2)))
                .unwrap_err()
                .contains("out of range")
        );
        let err = save_attachments(&id(), &atts, &plan(AttachmentTarget::Name("b.txt".into())))
            .unwrap_err();
        assert!(err.contains("a.txt"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
