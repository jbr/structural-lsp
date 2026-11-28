//! The rename flow: resolve, ask the server for the edit, check it against
//! disk, preview or apply.

use super::Mode;
use super::render::{FileChange, Prepared, render_applied, render_preview};
use crate::lsp::definition::elided;
use crate::lsp::edits::{self, FileRename, Located, Plan};
use crate::session::Operation;
use crate::tools::listing::relative_display;
use crate::tools::resolution::{Resolved, Target, resolve_target, server_named, sync_target};
use crate::workspace::Workspace;
use anyhow::{Context, Result, bail};
use lsp_types::WorkspaceEdit;
use serde_json::Value;
use std::path::Path;

pub(super) fn run(
    state: &mut Operation<'_>,
    target: Target<'_>,
    new_name: &str,
    mode: Mode,
    digest: Option<&str>,
) -> Result<String> {
    if new_name.is_empty() || new_name.chars().any(char::is_whitespace) {
        bail!("`new_name` must be a single name without whitespace");
    }
    let root = target.view.to_path_buf();
    let found = match resolve_target(state, target)? {
        Resolved::Listed(listing) => return Ok(listing),
        Resolved::One(found) => *found,
    };
    let header = crate::tools::definition::target_header(state, &root, &found)?;
    let (_, synced) = sync_target(state, &root, &found)?;
    let server = server_named(state, &found.identity.server)?;
    if !server.supports("renameProvider") {
        return Ok(format!(
            "{header}\nrename is not supported by {}\n",
            server.name()
        ));
    }
    let old_name = found.name.clone();
    if old_name == new_name {
        bail!("`new_name` is already the name");
    }
    // A module whose definition is its whole file has no name token there;
    // the rename goes to where the module is declared (the origin).
    let (uri, position) = if crate::lsp::definition::is_whole_file(
        &synced.text,
        found.target.selection_range,
        server.encoding(),
    ) {
        let origin = &found.identity.origin.location;
        let path = crate::lsp::definition::candidate_path(&origin.uri)
            .context("the origin of a file-level definition is not a file path")?;
        let origin_synced = server.sync(&path)?;
        (origin_synced.uri, origin.range.start)
    } else {
        (synced.uri.clone(), found.target.selection_range.start)
    };
    server.wait_ready()?;
    // The server may say nothing here can be renamed; that is the answer.
    let prepares = server
        .capabilities()
        .pointer("/renameProvider/prepareProvider")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if prepares && server.prepare_rename(&uri, position)?.is_null() {
        return Ok(format!(
            "{header}\nnot applicable: {} cannot rename `{old_name}` here\n",
            server.name()
        ));
    }
    let raw = server.rename(&uri, position, new_name)?;
    if raw.is_null() {
        return Ok(format!(
            "{header}\nno edits: {} returned nothing for renaming `{old_name}`\n",
            server.name()
        ));
    }
    let edit: WorkspaceEdit = serde_json::from_value(raw)
        .with_context(|| format!("{} returned an unrecognizable rename result", server.name()))?;
    let plan = edits::normalize(&edit)?;
    if plan.edit_count() == 0 && plan.renames.is_empty() {
        return Ok(format!(
            "{header}\nno edits: {} returned an empty edit for renaming `{old_name}`\n",
            server.name()
        ));
    }
    let encoding = server.encoding();
    let server_name = server.name().to_string();
    // The server's own rename caveat, the same on the preview and the
    // applied summary; not digest input (it does not depend on the plan).
    let note = server.adapter().rename_note(&old_name);
    let prepared = prepare(&root, &plan, &old_name, encoding, &server_name, note)?;
    let title = format!("rename {old_name} → {new_name} · {header}");

    match mode {
        Mode::Preview => Ok(render_preview(&title, &prepared)),
        Mode::Apply => {
            if digest != Some(prepared.digest.as_str()) {
                let why = match digest {
                    None => "no digest given".to_string(),
                    Some(_) => "the digest does not match: something the rename touches changed since the preview".to_string(),
                };
                return Ok(format!(
                    "nothing applied: {why}; a fresh preview follows\n{}",
                    render_preview(&title, &prepared)
                ));
            }
            // Before it, a shutdown already requested fails the call with
            // nothing written; after it, the call returns what it wrote
            // (`docs/shutdown.md`).
            state.commit()?;
            write(&root, &prepared)?;
            let mut applied = render_applied(&title, &prepared);
            // The files are written whatever the servers do next: one that
            // stops now (a shutdown, a crash) costs the re-sync, not the edit.
            if let Err(error) = resync(state, &found.identity.server, &prepared) {
                applied.push_str(&format!(
                    "the files are written; the servers were not brought back in step: {error:#}\n"
                ));
            }
            Ok(applied)
        }
    }
}

/// Read every file the plan touches, check each edit against that text,
/// and compute the new texts, the changed lines and the digest. Nothing is
/// written.
fn prepare(
    root: &Path,
    plan: &Plan,
    old_name: &str,
    encoding: crate::lsp::positions::Encoding,
    server: &str,
    note: Option<String>,
) -> Result<Prepared> {
    let mut files = Vec::with_capacity(plan.files.len());
    let mut digest_inputs: Vec<(&Path, String, Vec<Located>)> = Vec::new();
    for file in &plan.files {
        let text = std::fs::read_to_string(&file.path)
            .with_context(|| format!("reading {} for the rename", file.path.display()))?;
        let located: Vec<Located> =
            edits::locate(&text, &file.edits, encoding).with_context(|| {
                format!(
                    "{}'s edit to {}",
                    server,
                    relative_display(root, &file.path)
                )
            })?;
        for edit in &located {
            let current = &text[edit.start..edit.end];
            // What was expected and what was read, and no cause: a stale
            // index and a misread name arrive here alike (docs/correctness.md).
            if !current.is_empty() && current != old_name {
                bail!(
                    "{server}'s rename edit at {}:{} would replace `{}`, not `{}`: the edit and \
                     the file on disk disagree, so nothing was written",
                    relative_display(root, &file.path),
                    text[..edit.start].matches('\n').count() + 1,
                    elided(current),
                    elided(old_name),
                );
            }
        }
        let changes = edits::line_changes(&text, &located);
        let after = edits::apply(&text, &located);
        files.push(FileChange {
            path: file.path.clone(),
            display: relative_display(root, &file.path),
            edits: located.len(),
            changes,
            after,
        });
        digest_inputs.push((&file.path, text, located));
    }
    for rename in &plan.renames {
        if !rename.from.exists() {
            bail!(
                "the rename moves {}, which does not exist",
                relative_display(root, &rename.from)
            );
        }
        if rename.to.exists() {
            bail!(
                "the rename moves {} to {}, which already exists",
                relative_display(root, &rename.from),
                relative_display(root, &rename.to)
            );
        }
    }
    let digest = edits::digest(
        &digest_inputs
            .iter()
            .map(|(path, text, located)| (*path, text.as_str(), located.as_slice()))
            .collect::<Vec<_>>(),
        &plan.renames,
    );
    Ok(Prepared {
        root: root.to_path_buf(),
        files,
        renames: plan.renames.clone(),
        digest,
        note,
    })
}

/// Write the new texts and move the files. Nothing here talks to a server,
/// so a server stopping mid-rename cannot leave the edit partly applied;
/// only a filesystem error can, and the error names the step
/// (`docs/tools.md`).
fn write(root: &Path, prepared: &Prepared) -> Result<()> {
    for file in &prepared.files {
        std::fs::write(&file.path, &file.after)
            .with_context(|| format!("writing {}", file.display))?;
    }
    for FileRename { from, to } in &prepared.renames {
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::rename(from, to).with_context(|| {
            format!(
                "moving {} to {}",
                relative_display(root, from),
                relative_display(root, to)
            )
        })?;
    }
    Ok(())
}

/// Bring every server back in step with what [`write`] did: a moved file
/// is closed under its old path on whichever server owned it, then every
/// owned document is re-synced and the target's server is waited for, so
/// the next query sees the rename.
///
/// Every step is attempted whatever an earlier one did, so one server that
/// stopped does not leave the others holding a moved file or stale text.
/// The failures are reported together once all steps have run.
fn resync(state: &mut Workspace, server: &str, prepared: &Prepared) -> Result<()> {
    let mut failures: Vec<String> = Vec::new();
    for FileRename { from, .. } in &prepared.renames {
        // Every running server, so any that owns the moved file forgets it.
        for index in 0..state.slots().len() {
            if let Ok(server) = state.server_mut(index)
                && let Err(error) = server.moved(from)
            {
                failures.push(format!("{}: {error:#}", server.name()));
            }
        }
    }
    match server_named(state, server) {
        Ok(server) => {
            if let Err(error) = server.sync_owned() {
                failures.push(format!("{}: {error:#}", server.name()));
            }
            if let Err(error) = server.wait_ready() {
                failures.push(format!("{}: {error:#}", server.name()));
            }
        }
        Err(error) => failures.push(format!("{server}: {error:#}")),
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!("{}", failures.join("; "))
    }
}
