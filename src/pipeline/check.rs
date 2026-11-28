use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
};

use crate::{
    cli,
    lockfile::Lockfile,
    manifest::{self, Manifest},
    target::Target,
};

use super::{
    AVAILABLE_BUILD_FLAGS, SOURCE_DIRECTORY, TYPE_BIN_ENTRY, TYPE_LIB_ENTRY, apply_pkg_args,
    compiler_command, ensure_lockfile, parallel_map, valid_output_name, validate_lockfile_or_exit,
};

const CHECK_ALL_ENTRY: &str = ".zora-check-all.zn";

pub fn cmd_check(manifest: &Manifest, root: &Path, avoid_execution: bool, all: bool) -> Lockfile {
    // Lockfile and Zeen version checks

    let lockfile = ensure_lockfile(root, manifest);
    validate_lockfile_or_exit(&lockfile);

    // Paths checks

    let src_available = root.join("src").is_dir();

    if !src_available {
        cli::exit_with_error("Source directory `src` not found");
    }

    let entry_file = match manifest.package.r#type {
        manifest::PackageType::Bin => TYPE_BIN_ENTRY,
        manifest::PackageType::Static | manifest::PackageType::Dynamic => TYPE_LIB_ENTRY,
    };
    let entry_path = root.join(SOURCE_DIRECTORY).join(entry_file);

    if !entry_path.is_file() {
        cli::exit_with_error(format!(
            "Entry source not found (for your package its `{}/{}`)",
            SOURCE_DIRECTORY, entry_file
        ));
    }

    // Build section checks

    if let Some(ref build_section) = manifest.build {
        if let Some(ref output) = build_section.output
            && !valid_output_name(output)
        {
            cli::exit_with_error("Field `[build].output` should have only name without extension");
        }

        validate_flags(build_section.flags.as_deref());
        validate_codegen_units(build_section.codegen_units.as_ref());

        for over in build_section.overrides() {
            if let Some(ref output) = over.output
                && !valid_output_name(output)
            {
                cli::exit_with_error(
                    "Field `[build].output` should have only name without extension",
                );
            }

            validate_flags(over.flags.as_deref());
            validate_codegen_units(over.codegen_units.as_ref());
        }
    }

    // Zeen sources check (via `--check` flag)

    if avoid_execution {
        return lockfile;
    }

    let src_dir = root.join(SOURCE_DIRECTORY);
    let target = Target::host();
    let started = std::time::Instant::now();

    cli::println_info(
        "Starting",
        format!("checks for project (root: `{}`)", root.display()),
    );
    cli::println_info("Target", format!("triple `{}`", target.triple));

    let emit_object = manifest.package.r#type != manifest::PackageType::Bin;

    if !run_check(
        root,
        &src_dir,
        &lockfile,
        Path::new(entry_file),
        emit_object,
    ) {
        std::process::exit(1);
    }

    if all && !check_all_modules(root, &src_dir, entry_file, &lockfile) {
        std::process::exit(1);
    }

    cli::println_info(
        "Check",
        format!(
            "all checks passed (in {:.2}s)",
            started.elapsed().as_secs_f64()
        ),
    );

    lockfile
}

fn check_all_modules(root: &Path, src_dir: &Path, entry_file: &str, lockfile: &Lockfile) -> bool {
    let stale_entry = src_dir.join(CHECK_ALL_ENTRY);

    let _ = fs::remove_file(&stale_entry);

    let files: Vec<PathBuf> = source_files(src_dir)
        .into_iter()
        .filter(|file| file != &stale_entry)
        .filter(|file| file.strip_prefix(src_dir).unwrap_or(file) != Path::new(entry_file))
        .collect();

    if files.is_empty() {
        return true;
    }

    cli::println_info(
        "Checking",
        format!("{} file(s) of the project", files.len()),
    );

    let results = parallel_map(files, |file| {
        let relative = file.strip_prefix(src_dir).unwrap_or(&file).to_path_buf();
        let output = check_file(root, src_dir, lockfile, &relative, true);

        (relative, output)
    });

    let mut success = true;

    for (relative, output) in results {
        if !output.status.success() {
            success = false;

            cli::println_info("Failed", relative.to_string_lossy());
        }

        report_check_output(&output);
    }

    success
}

fn run_check(
    root: &Path,
    src_dir: &Path,
    lockfile: &Lockfile,
    entry: &Path,
    emit_object: bool,
) -> bool {
    let output = check_file(root, src_dir, lockfile, entry, emit_object);

    report_check_output(&output);

    output.status.success()
}

fn check_file(
    root: &Path,
    src_dir: &Path,
    lockfile: &Lockfile,
    entry: &Path,
    emit_object: bool,
) -> std::process::Output {
    let mut command = compiler_command(src_dir);
    apply_pkg_args(&mut command, lockfile, root);

    command.arg(entry).arg("--check");

    if emit_object {
        command.arg("--emit").arg("OBJ");
    }

    command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| cli::exit_with_error(format!("Check command error: {}", err)))
}

fn report_check_output(output: &std::process::Output) {
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream);

        for line in text.lines() {
            if line.starts_with("Building from ")
                || line.starts_with("Target triple ")
                || line.starts_with("Check all checks passed")
            {
                continue;
            }

            eprintln!("{line}");
        }
    }
}

fn source_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();

    collect_source_files(dir, &mut files);
    files.sort();

    files
}

fn collect_source_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|err| {
        cli::exit_with_error(format!("Unable to read `{}`: {err}", dir.to_string_lossy()))
    });

    for entry in entries {
        let entry = entry.unwrap_or_else(|err| {
            cli::exit_with_error(format!("Unable to read `{}`: {err}", dir.to_string_lossy()))
        });

        let path = entry.path();

        if path.is_dir() {
            collect_source_files(&path, files);
            continue;
        }

        if path.extension().and_then(|extension| extension.to_str()) == Some("zn") {
            files.push(path);
        }
    }
}

fn validate_flags(flags: Option<&[String]>) {
    let Some(flags) = flags else {
        return;
    };

    flags.iter().for_each(|flag| {
        if !AVAILABLE_BUILD_FLAGS.contains(&flag.as_str()) {
            cli::exit_with_error(format!("Field `[build].flags` doesn't have '{}'", flag));
        }
    });
}

fn validate_codegen_units(units: Option<&manifest::CodegenUnits>) {
    match units {
        Some(manifest::CodegenUnits::Count(0)) => cli::exit_with_error(
            "Field `[build].codegen-units` should be a positive integer or `auto`",
        ),
        Some(manifest::CodegenUnits::Named(name)) if name != "auto" => cli::exit_with_error(
            "Field `[build].codegen-units` should be a positive integer or `auto`",
        ),
        _ => {}
    }
}
