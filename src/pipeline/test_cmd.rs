use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

use colored::Colorize;

use crate::{cli, fsio, manifest::Manifest, tests::DiscoveredTest};

use super::{
    apply_pkg_args, cmd_check, compiler_command, fingerprint, load_optional_lockfile, parallel_map,
};

const MARKER: &str = "__zora_test__:";
const CACHE_MARKER: &str = ".complete";

#[derive(Clone)]
struct TestJob {
    file: String,
    module: String,
    names: Vec<String>,
    should_fail: bool,
    entry_path: PathBuf,
    bin_path: PathBuf,
}

impl TestJob {
    fn new(
        file: String,
        module: String,
        names: Vec<String>,
        should_fail: bool,
        cache_dir: &Path,
    ) -> Self {
        let key = if should_fail {
            format!("{}_{}", module, names[0])
        } else {
            module.clone()
        };
        let entry_path = cache_dir.join(format!("{key}.zn"));
        let bin_path = cache_dir.join(format!("{key}{}", std::env::consts::EXE_SUFFIX));

        Self {
            file,
            module,
            names,
            should_fail,
            entry_path,
            bin_path,
        }
    }

    fn label(&self, name: &str) -> String {
        format!("{}.{}", self.module, name)
    }
}

struct JobResult {
    job: TestJob,
    passed: usize,
    failed: usize,
    skipped: usize,
    failed_index: Option<usize>,
    output: Option<String>,
}

pub fn cmd_test(manifest: &Manifest, root: &Path, silent: bool) {
    let started = std::time::Instant::now();

    let _ = cmd_check(manifest, root, true, false);

    let found = crate::tests::discover_tests(root);

    if found.is_empty() {
        cli::println_warn("No tests found in `tests/`");

        return;
    }

    let root = fs::canonicalize(root).unwrap_or_else(|err| {
        cli::exit_with_error(format!("Unable to resolve project root: {err}"))
    });

    let lockfile = load_optional_lockfile(&root)
        .unwrap_or_else(|| cli::exit_with_error("Lockfile missing after check"));

    let compiler_version = super::ZEEN_VERSION.0.to_string();
    let project_fingerprint = fingerprint::compute_tests(&root, &compiler_version);
    let cache_root = root.join("dist").join("tests");
    let cache_dir = cache_root.join(&project_fingerprint);

    let jobs = build_jobs(&found, &cache_dir);
    let cache_ready =
        cache_dir.join(CACHE_MARKER).is_file() && jobs.iter().all(|job| job.bin_path.is_file());

    remove_old_caches(&cache_root, &cache_dir);

    if !cache_ready {
        let _ = fs::remove_dir_all(&cache_dir);

        fs::create_dir_all(&cache_dir).unwrap_or_else(|err| {
            cli::exit_with_error(format!(
                "Unable to create test cache `{}`: {err}",
                cache_dir.to_string_lossy()
            ))
        });

        cli::println_info("Compiling", format!("{} test binaries", jobs.len()));

        let compiled = parallel_map(jobs.clone(), |job| {
            compile_job(&job, &root, &lockfile, &cache_dir)
        });

        let mut errors = Vec::new();

        for (job, result) in jobs.iter().zip(compiled) {
            if let Err(stderr) = result {
                errors.push((job, stderr));
            }
        }

        if !errors.is_empty() {
            for (job, stderr) in errors {
                cli::println_basic(format!(
                    "  test {} ... {}",
                    job.label(&job.names.join(", ")),
                    "[COMPILE ERROR]".red()
                ));
                cli::println_basic(stderr);
            }

            std::process::exit(1);
        }

        fsio::write(&cache_dir.join(CACHE_MARKER), &project_fingerprint);
    }

    let results = parallel_map(jobs, |job| run_job(&job));

    report_results(&results, silent);

    let passed: usize = results.iter().map(|result| result.passed).sum();
    let failed: usize = results.iter().map(|result| result.failed).sum();
    let skipped: usize = results.iter().map(|result| result.skipped).sum();

    if failed == 0 {
        let message = if skipped == 0 {
            format!("{passed} passed in {:.2}s", started.elapsed().as_secs_f32())
        } else {
            format!(
                "{passed} passed, {skipped} skipped in {:.2}s",
                started.elapsed().as_secs_f32()
            )
        };

        cli::println_info("\nTests", message);
        cli::println_basic("");

        return;
    }

    cli::println_info(
        "\nTests",
        format!(
            "{passed} passed, {failed} failed, {skipped} skipped in {:.2}s",
            started.elapsed().as_secs_f32()
        ),
    );

    for result in &results {
        let Some(index) = result.failed_index else {
            continue;
        };

        if let Some(name) = result.job.names.get(index) {
            cli::println_basic(format!("  {}", result.job.label(name)));
        }
    }

    cli::println_basic("");
    std::process::exit(1);
}

fn build_jobs(found: &[DiscoveredTest], cache_dir: &Path) -> Vec<TestJob> {
    let mut files: BTreeMap<String, Vec<&DiscoveredTest>> = BTreeMap::new();

    for test in found {
        files.entry(test.file.0.clone()).or_default().push(test);
    }

    let mut jobs = Vec::new();

    for (file, tests) in files {
        let module = tests[0].module.0.clone();
        let normal: Vec<&DiscoveredTest> = tests
            .iter()
            .copied()
            .filter(|test| !test.should_fail)
            .collect();

        if !normal.is_empty() {
            let names = normal
                .iter()
                .map(|test| test.name.0.clone())
                .collect::<Vec<_>>();

            jobs.push(TestJob::new(
                file.clone(),
                module.clone(),
                names,
                false,
                cache_dir,
            ));
        }

        for test in tests.iter().copied().filter(|test| test.should_fail) {
            jobs.push(TestJob::new(
                file.clone(),
                module.clone(),
                vec![test.name.0.clone()],
                true,
                cache_dir,
            ));
        }
    }

    jobs
}

fn compile_job(
    job: &TestJob,
    root: &Path,
    lockfile: &crate::lockfile::Lockfile,
    cache_dir: &Path,
) -> Result<(), String> {
    let contents = entry_contents(job);

    fsio::write(&job.entry_path, contents);

    let mut compile = compiler_command(cache_dir);

    compile
        .arg(&job.entry_path)
        .arg(&job.bin_path)
        .arg("--mode")
        .arg("Debug")
        .arg("--pkg")
        .arg(format!("tests={}", root.join("tests").to_string_lossy()));

    apply_pkg_args(&mut compile, lockfile, root);

    compile.stdout(Stdio::null()).stderr(Stdio::piped());

    let compiled = compile
        .output()
        .unwrap_or_else(|err| cli::exit_with_error(format!("Unable to run compiler: {err}")));

    if compiled.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&compiled.stderr).into_owned())
    }
}

fn entry_contents(job: &TestJob) -> String {
    let mut contents = format!("use tests.{};\n\nfn main() {{\n", job.module);

    for name in &job.names {
        contents.push_str(&format!("    @println(\"{MARKER}{name}\");\n"));
        contents.push_str(&format!("    {name}();\n"));
    }

    contents.push_str("}\n");

    contents
}

fn run_job(job: &TestJob) -> JobResult {
    let run = Command::new(&job.bin_path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| cli::exit_with_error(format!("Unable to run test: {err}")));

    let code = run.status.code().unwrap_or(1);

    if job.should_fail {
        if code != 0 {
            return JobResult {
                job: job.clone(),
                passed: 1,
                failed: 0,
                skipped: 0,
                failed_index: None,
                output: None,
            };
        }

        return JobResult {
            job: job.clone(),
            passed: 0,
            failed: 1,
            skipped: 0,
            failed_index: Some(0),
            output: Some(test_output(&run)),
        };
    }

    let seen = seen_markers(&run.stdout, &job.names);

    if code == 0 {
        let passed = if seen.is_empty() {
            job.names.len()
        } else {
            seen.len()
        };

        return JobResult {
            job: job.clone(),
            passed,
            failed: 0,
            skipped: job.names.len() - passed,
            failed_index: None,
            output: None,
        };
    }

    let failed_index = seen.last().copied().unwrap_or(0);

    JobResult {
        job: job.clone(),
        passed: failed_index,
        failed: 1,
        skipped: job.names.len() - failed_index - 1,
        failed_index: Some(failed_index),
        output: Some(test_output(&run)),
    }
}

fn seen_markers(stdout: &[u8], names: &[String]) -> Vec<usize> {
    let text = String::from_utf8_lossy(stdout);
    let mut seen = Vec::new();

    for line in text.lines() {
        let Some(position) = line.find(MARKER) else {
            continue;
        };

        let name = line[position + MARKER.len()..].trim();

        if let Some(index) = names.iter().position(|candidate| candidate == name) {
            seen.push(index);
        }
    }

    seen
}

fn test_output(output: &Output) -> String {
    let mut text = String::new();

    for stream in [&output.stdout, &output.stderr] {
        for line in String::from_utf8_lossy(stream).lines() {
            if line.contains(MARKER) {
                continue;
            }

            text.push_str(line);
            text.push('\n');
        }
    }

    text
}

fn report_results(results: &[JobResult], silent: bool) {
    let mut current_file = String::new();

    for result in results {
        if !silent && result.job.file != current_file {
            current_file = result.job.file.clone();

            cli::println_info("\nTests", format!("from `tests/{}`:", current_file));
        }

        for (index, name) in result.job.names.iter().enumerate() {
            let label = result.job.label(name);

            if index < result.passed {
                if !silent {
                    cli::println_basic(format!("  test {label} ... {}", "[OK]".green()));
                }

                continue;
            }

            if result.failed_index == Some(index) {
                cli::println_basic(format!("  test {label} ... {}", "[FAILED]".red()));

                if let Some(output) = &result.output {
                    cli::println_basic("");

                    for line in output.lines() {
                        cli::println_basic(format!(
                            "{} {line}",
                            format!("[{label}]:").bright_black()
                        ));
                    }

                    cli::println_basic("");
                }

                continue;
            }

            if !silent {
                cli::println_basic(format!("  test {label} ... {}", "[SKIPPED]".yellow()));
            }
        }
    }
}

fn remove_old_caches(cache_root: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(cache_root) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();

        if path == keep || !path.is_dir() {
            continue;
        }

        let _ = fs::remove_dir_all(path);
    }
}
