use std::{path::Path, process::Command};

use crate::{cli, pipeline::FORMATTER_COMMAND, pipeline::SOURCE_DIRECTORY};

pub fn cmd_fmt(args: cli::FmtArgs, root: &Path) {
    let src = root.join(SOURCE_DIRECTORY);

    if !src.is_dir() {
        cli::exit_with_error("Source directory `src` not found");
    }

    let status = formatter_command(&src, args.check)
        .status()
        .unwrap_or_else(|err| {
            cli::exit_with_error(format!(
                "Unable to run `{FORMATTER_COMMAND}`: {err}. Install the Zeen tools or add `{FORMATTER_COMMAND}` to PATH"
            ))
        });

    if !status.success() {
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn formatter_command(src_dir: &Path, check: bool) -> Command {
    let mut command = Command::new(FORMATTER_COMMAND);
    command.arg(src_dir);

    if check {
        command.arg("--check");
    }

    command
}

#[cfg(test)]
mod tests {
    use super::*;

    fn command_args(command: &Command) -> Vec<String> {
        command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn formats_source_directory() {
        let command = formatter_command(Path::new("/project/src"), false);

        assert_eq!(command_args(&command), ["/project/src"]);
    }

    #[test]
    fn passes_check_flag() {
        let command = formatter_command(Path::new("/project/src"), true);

        assert_eq!(command_args(&command), ["/project/src", "--check"]);
    }
}
