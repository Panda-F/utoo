use anyhow::{Context, Result};
use colored::Colorize;
use std::collections::HashMap;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::error::CliError;
use crate::helper::workspace::find_project_root;
use crate::model::RunMode;
use crate::model::cli_output::{
    PackFile, PackOutput, PackResult as CliPackResult, WorkspacePackResult,
};
use crate::service::pm_pack as pack_service;
use crate::service::script::ScriptOutput;
use crate::service::workspace::{
    OrderedWorkspaceRoots, PrivateMemberPolicy, WorkspaceFilter, WorkspaceService,
};
use crate::util::format_print::print_pack_details;
use crate::util::invocation;
use crate::util::presenter::emit;
use crate::util::user_config::get_or_load_package_json;

pub async fn pack(
    path: Option<String>,
    pack_destination: Option<PathBuf>,
    filter: WorkspaceFilter,
    skip_private: bool,
    mode: RunMode,
) -> Result<()> {
    let current_dir = std::env::current_dir()?;
    let destination = pack_destination.map(|p| current_dir.join(p));
    let output = if invocation::json() {
        ScriptOutput::Machine
    } else {
        ScriptOutput::Verbose
    };

    if matches!(filter, WorkspaceFilter::Current) {
        let package_root = if let Some(p) = path {
            PathBuf::from(p)
        } else {
            current_dir.clone()
        };
        let (result, tarball_path) =
            pack_one(&package_root, destination.as_deref(), mode, output).await?;

        if !invocation::json() {
            print_human_pack_result(&result, tarball_path.as_deref())?;
            return Ok(());
        }

        let cli_result = build_cli_pack_result(result, tarball_path, mode, &current_dir);
        return emit("pack", &PackOutput::Single(cli_result), || Ok(()));
    }

    if path.is_some() {
        return Err(CliError::usage(
            "Cannot combine a positional package path with --recursive/-r or --filter/--workspace",
        )
        .into());
    }

    let roots = resolve_pack_roots(&current_dir, filter, skip_private).await?;

    // Pre-collect planned output paths across all selected members so repeated
    // runs exclude previous run outputs during file collection without hiding
    // unrelated `.tgz` files.
    let mut excluded_outputs = Vec::with_capacity(roots.len());
    for package_root in &roots {
        if let Ok(pkg) = get_or_load_package_json(package_root).await
            && !pkg.version.is_empty()
        {
            let name = pkg
                .publish_config
                .as_ref()
                .and_then(|cfg| cfg.extra.get("name").and_then(|v| v.as_str()))
                .filter(|name| !name.is_empty())
                .unwrap_or(&pkg.name);
            let output_dir = destination.as_deref().unwrap_or(package_root.as_path());
            excluded_outputs
                .push(output_dir.join(pack_service::tarball_filename_for(name, &pkg.version)));
        }
    }

    // Pack every selected workspace in memory before writing any tarballs to
    // disk so:
    // 1. A tarball written to `--pack-destination` inside another member's
    //    directory cannot be swept into a later package's archive.
    // 2. Output filename collisions across members (including case-insensitive
    //    filesystems) fail before overwriting anything.
    let mut packed = Vec::with_capacity(roots.len());
    for package_root in roots {
        let result = pack_service::pack_with_excluded_paths(
            &package_root,
            output,
            destination.as_deref(),
            &excluded_outputs,
        )
        .await
        .with_context(|| format!("Failed to pack {}", package_root.display()))?;
        let actual_output = destination
            .as_deref()
            .unwrap_or(package_root.as_path())
            .join(result.tarball_filename());
        excluded_outputs.push(actual_output);
        packed.push((package_root, result));
    }

    let planned_paths = plan_workspace_tarball_paths(&packed, destination.as_deref(), mode)?;

    if mode == RunMode::Live
        && let Some(dest) = destination.as_deref()
    {
        crate::fs::create_dir_all(dest)
            .await
            .with_context(|| format!("Failed to create pack destination {}", dest.display()))?;
    }

    let mut packages = Vec::with_capacity(packed.len());
    for ((_package_root, result), tarball_path) in packed.into_iter().zip(planned_paths) {
        if let Some(path) = tarball_path.as_deref() {
            crate::fs::write(path, &result.tarball_data)
                .await
                .with_context(|| format!("Failed to write tarball to {}", path.display()))?;
        }

        if !invocation::json() {
            print_human_pack_result(&result, tarball_path.as_deref())?;
        } else {
            packages.push(build_cli_pack_result(
                result,
                tarball_path,
                mode,
                &current_dir,
            ));
        }
    }

    if !invocation::json() {
        return Ok(());
    }

    let output = WorkspacePackResult {
        dry_run: mode == RunMode::DryRun,
        packages,
    };
    emit("pack", &PackOutput::Workspace(output), || Ok(()))
}

fn plan_workspace_tarball_paths(
    packed: &[(PathBuf, pack_service::PackResult)],
    destination: Option<&Path>,
    mode: RunMode,
) -> Result<Vec<Option<PathBuf>>> {
    if mode == RunMode::DryRun {
        return Ok(vec![None; packed.len()]);
    }

    let mut seen_exact: HashMap<PathBuf, String> = HashMap::with_capacity(packed.len());
    let mut seen_folded: HashMap<PathBuf, (PathBuf, String)> = HashMap::with_capacity(packed.len());
    let mut case_insensitive_dirs: HashMap<PathBuf, bool> = HashMap::new();
    let mut planned = Vec::with_capacity(packed.len());

    for (package_root, result) in packed {
        let output_dir = destination.unwrap_or(package_root.as_path());
        let filename = result.tarball_filename();
        let raw_path = output_dir.join(&filename);
        let exact_key = normalize_lexical_path(&raw_path);
        if let Some(existing_pkg) = seen_exact.insert(exact_key.clone(), result.name.clone()) {
            anyhow::bail!(
                "Tarball filename collision at {}: both '{}' and '{}' produce '{}'",
                raw_path.display(),
                existing_pkg,
                result.name,
                filename
            );
        }

        let folded_key = case_fold_path(&exact_key);
        if let Some((existing_path, existing_pkg)) = seen_folded.get(&folded_key) {
            if is_dir_case_insensitive(output_dir, &mut case_insensitive_dirs) {
                anyhow::bail!(
                    "Tarball filename collision on case-insensitive filesystem: '{}' ({}) and '{}' ({}) map to the same output path",
                    existing_pkg,
                    existing_path.display(),
                    result.name,
                    raw_path.display()
                );
            }
        } else {
            seen_folded.insert(folded_key, (raw_path.clone(), result.name.clone()));
        }

        planned.push(Some(raw_path));
    }

    Ok(planned)
}

fn case_fold_path(path: &Path) -> PathBuf {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect()
}

fn is_dir_case_insensitive(dir: &Path, cache: &mut HashMap<PathBuf, bool>) -> bool {
    let probe_dir = dir
        .ancestors()
        .find(|ancestor| ancestor.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    if let Some(&cached) = cache.get(&probe_dir) {
        return cached;
    }

    let result = probe_dir_case_insensitive(&probe_dir);
    cache.insert(probe_dir, result);
    result
}

fn probe_dir_case_insensitive(dir: &Path) -> bool {
    let Ok(probe) = tempfile::Builder::new()
        .prefix(".utoo-case-probe-A-")
        .tempfile_in(dir)
    else {
        return cfg!(any(target_os = "macos", windows));
    };

    let Some(file_name) = probe.path().file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower_path = probe.path().with_file_name(file_name.to_ascii_lowercase());

    #[cfg(unix)]
    {
        if let (Ok(orig_meta), Ok(lower_meta)) = (
            std::fs::symlink_metadata(probe.path()),
            std::fs::symlink_metadata(&lower_path),
        ) {
            return orig_meta.dev() == lower_meta.dev() && orig_meta.ino() == lower_meta.ino();
        }
        false
    }

    #[cfg(not(unix))]
    {
        lower_path.try_exists().unwrap_or(false)
    }
}

fn normalize_lexical_path(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut normalized = PathBuf::new();
    for component in abs.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

async fn pack_one(
    package_root: &Path,
    destination: Option<&Path>,
    mode: RunMode,
    output: ScriptOutput,
) -> Result<(pack_service::PackResult, Option<PathBuf>)> {
    let result =
        pack_service::pack_with_excluded_paths(package_root, output, destination, &[]).await?;

    let tarball_path = match mode {
        RunMode::DryRun => None,
        RunMode::Live => {
            let output_dir = destination.unwrap_or(package_root);
            if destination.is_some() {
                crate::fs::create_dir_all(output_dir)
                    .await
                    .with_context(|| {
                        format!("Failed to create pack destination {}", output_dir.display())
                    })?;
            }
            let tarball_path = output_dir.join(result.tarball_filename());
            crate::fs::write(&tarball_path, &result.tarball_data)
                .await
                .with_context(|| {
                    format!("Failed to write tarball to {}", tarball_path.display())
                })?;
            Some(tarball_path)
        }
    };

    Ok((result, tarball_path))
}

async fn resolve_pack_roots(
    cwd: &Path,
    filter: WorkspaceFilter,
    skip_private: bool,
) -> Result<Vec<PathBuf>> {
    let is_selected = matches!(filter, WorkspaceFilter::Selected(_));
    let root = find_project_root(cwd).await?;
    let private_policy = if skip_private {
        PrivateMemberPolicy::Skip
    } else {
        PrivateMemberPolicy::Include
    };

    match WorkspaceService::resolve_ordered_roots(&root, filter, private_policy).await? {
        OrderedWorkspaceRoots::Current => {
            if skip_private
                && get_or_load_package_json(&root)
                    .await?
                    .private
                    .unwrap_or(false)
            {
                anyhow::bail!("No publishable workspace packages found");
            }
            Ok(vec![root])
        }
        OrderedWorkspaceRoots::Members(roots) if roots.is_empty() => {
            if skip_private {
                anyhow::bail!("No publishable workspace packages found");
            }
            if is_selected {
                anyhow::bail!("No workspace packages matched the given --filter");
            }
            anyhow::bail!("No workspace packages found");
        }
        OrderedWorkspaceRoots::Members(roots) => Ok(roots),
    }
}

fn print_human_pack_result(
    result: &pack_service::PackResult,
    tarball_path: Option<&Path>,
) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    print_pack_details(&mut stdout, result, None)?;
    match tarball_path {
        None => writeln!(
            stdout,
            "{}",
            "(dry run) Tarball not written to disk".yellow()
        )?,
        Some(path) => writeln!(stdout, "{} {}", "Tarball:".dimmed(), path.display())?,
    }
    Ok(())
}

fn build_cli_pack_result(
    result: pack_service::PackResult,
    tarball_path: Option<PathBuf>,
    mode: RunMode,
    current_dir: &Path,
) -> CliPackResult {
    let mut files = result
        .files
        .iter()
        .map(|(path, size)| PackFile {
            path: path.replace('\\', "/"),
            size: *size,
        })
        .collect::<Vec<_>>();
    files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    let tarball_path = tarball_path.map(|path| {
        let path = if path.is_absolute() {
            path
        } else {
            current_dir.join(path)
        };
        path.to_string_lossy().into_owned()
    });
    CliPackResult {
        name: result.name.clone(),
        version: result.version.clone(),
        filename: result.tarball_filename(),
        files,
        unpacked_size: result.unpacked_size,
        packed_size: result.packed_size,
        integrity: result.integrity.clone(),
        dry_run: mode == RunMode::DryRun,
        tarball_path,
    }
}
