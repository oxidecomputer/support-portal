// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};

use clap::{Parser, ValueEnum};
use progenitor::{GenerationSettings, Generator, TagStyle, typespace::TypespaceTrait};
use regex::Regex;
use semver::Version;

#[derive(Parser)]
#[command(name = "xtask")]
#[command(about = "build tasks")]
enum Xtask {
    #[command(about = "bump the global version number and open a pull request")]
    #[command(arg_required_else_help = true)]
    Bump {
        #[clap(long, help = "Allow non-main git branch or dirty tree")]
        dirty: bool,
        place: VersionPlace,
    },
    #[command(about = "generate spec, sdk and cli")]
    Generate,
}

#[derive(Clone, PartialEq, ValueEnum)]
enum VersionPlace {
    Major,
    Minor,
    Patch,
}

fn main() {
    if let Err(err) = run() {
        eprintln!("error: {}", err);
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let xtask = Xtask::parse();

    match xtask {
        Xtask::Bump { dirty, place } => bump(&place, dirty),
        Xtask::Generate => generate(),
    }
}

fn bump(place: &VersionPlace, dirty: bool) -> Result<(), String> {
    let root_path = workspace_root();
    ensure_release_state(&root_path, dirty)?;

    let old_version = read_workspace_version(&root_path)?;
    let bump_result = bump_on_pr_branch(&root_path, &old_version, place)?;

    let undo_command = [
        format!("git checkout {}", shell_quote(&bump_result.original_branch)),
        format!("git branch -D {}", shell_quote(&bump_result.bump_branch)),
    ]
    .join(" && ");
    let publish_command = [bump_result.push_cmd, bump_result.pr_cmd].join(" && \\\n    ");

    print_next_steps(&undo_command, &publish_command);

    Ok(())
}

fn print_next_steps(undo_cmd: &str, good_cmd: &str) {
    println!();
    println!("If you would like to undo:");
    println!("  {undo_cmd}");
    println!();
    println!("If this looks good:");
    println!("  {good_cmd}");
    println!();
}

struct BumpPrBranch {
    bump_branch: String,
    original_branch: String,
    push_cmd: String,
    pr_cmd: String,
}

fn bump_on_pr_branch(
    root_path: &Path,
    old_version: &Version,
    place: &VersionPlace,
) -> Result<BumpPrBranch, String> {
    let original_branch = git_output(root_path, ["branch", "--show-current"])?;
    let new_version = old_version.clone().up(place);
    let bump_branch = format!("bump_v{}", new_version);
    git_status(root_path, ["checkout", "-b", &bump_branch])?;

    println!("Bumping version number from {old_version} to {new_version}");
    bump_package_versions(root_path, &new_version)?;
    generate()?;

    println!();
    let commit_message = format!("Bump to v{}", new_version);
    git_status(
        root_path,
        [
            "add",
            "Cargo.toml",
            "Cargo.lock",
            "support-api-spec.json",
            "support-sdk/src/generated",
            "support-cli/src/generated",
        ],
    )?;
    git_status(root_path, ["commit", "-m", commit_message.as_str()])?;
    git_status(root_path, ["checkout", &original_branch])?;
    let quoted_bump_branch = shell_quote(&bump_branch);
    let quoted_commit_message = shell_quote(&commit_message);
    let push_command = format!("git push -q -u origin {quoted_bump_branch}");
    let pr_command = [
        "gh pr create --web --base main".to_string(),
        format!("--head {quoted_bump_branch}"),
        format!("--title {quoted_commit_message}"),
    ]
    .join(" ");

    Ok(BumpPrBranch {
        bump_branch,
        original_branch,
        push_cmd: push_command,
        pr_cmd: pr_command,
    })
}

fn bump_package_versions(root_path: &Path, version: &Version) -> Result<(), String> {
    update_workspace_version(root_path, version)?;

    println!("Running cargo check to update Cargo.lock...");
    let status = Command::new("cargo")
        .arg("check")
        .arg("-q")
        .current_dir(root_path)
        .status()
        .map_err(|e| format!("Failed to run cargo check: {}", e))?;
    if !status.success() {
        return Err("cargo check failed".to_string());
    }

    Ok(())
}

fn ensure_release_state(root_path: &Path, dirty: bool) -> Result<(), String> {
    let branch = git_output(root_path, ["branch", "--show-current"])?;
    if branch != "main" && !dirty {
        return Err(format!(
            "release must be run from main, currently on {}",
            branch
        ));
    }

    let status = git_output(root_path, ["status", "--porcelain", "--untracked-files=no"])?;
    if !status.is_empty() && !dirty {
        return Err("release requires no modified tracked files".to_string());
    }

    git_status(
        root_path,
        ["fetch", "origin", "main:refs/remotes/origin/main", "--tags"],
    )?;

    let local_main = git_output(root_path, ["rev-parse", "main"])?;
    let origin_main = git_output(root_path, ["rev-parse", "origin/main"])?;
    if local_main != origin_main {
        return Err([
            "Your local main does not match origin/main.".to_string(),
            format!("main:        {local_main:.7}"),
            format!("origin/main: {origin_main:.7}"),
            "Probably need to `git pull`".to_string(),
        ]
        .join("\n"));
    }

    Ok(())
}

fn read_workspace_version(root_path: &Path) -> Result<Version, String> {
    let cargo_toml = root_path.join("Cargo.toml");
    let contents = fs::read_to_string(cargo_toml).map_err(|e| e.to_string())?;
    let version_pattern = Regex::new(r#"(?m)^version = "(.*)"$"#).unwrap();
    let version_line = version_pattern
        .captures(&contents)
        .ok_or("could not find workspace package version")?;
    version_line
        .get(1)
        .unwrap()
        .as_str()
        .parse()
        .map_err(|e| format!("failed to parse workspace version: {}", e))
}

fn update_workspace_version(root_path: &Path, version: &Version) -> Result<(), String> {
    let cargo_toml = root_path.join("Cargo.toml");
    let contents = fs::read_to_string(&cargo_toml).map_err(|e| e.to_string())?;
    let version_pattern = Regex::new(r#"(?m)^version = "(.*)"$"#).unwrap();
    let version_line = version_pattern
        .captures(&contents)
        .ok_or("could not find workspace package version")?;
    let old_version_line = version_line.get(0).unwrap().as_str();
    let new_version_line = format!(r#"version = "{}""#, version);
    let new_contents = contents.replace(old_version_line, &new_version_line);
    fs::write(cargo_toml, new_contents).map_err(|e| e.to_string())?;
    println!("Updated workspace to {}", version);
    Ok(())
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'\''"#))
}

fn git_output<const N: usize>(root_path: &Path, args: [&str; N]) -> Result<String, String> {
    let output = Command::new("git")
        .args(args)
        .current_dir(root_path)
        .output()
        .map_err(|e| format!("failed to run git: {}", e))?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn git_status<const N: usize>(root_path: &Path, args: [&str; N]) -> Result<(), String> {
    let status = Command::new("git")
        .args(args)
        .current_dir(root_path)
        .status()
        .map_err(|e| format!("failed to run git: {}", e))?;
    if !status.success() {
        return Err(format!("git {} failed", args.join(" ")));
    }
    Ok(())
}

fn workspace_root() -> PathBuf {
    let xtask_path = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    xtask_path.parent().unwrap().to_path_buf()
}

trait Bump {
    fn up(self, place: &VersionPlace) -> Self;
}

impl Bump for Version {
    fn up(mut self, place: &VersionPlace) -> Self {
        match place {
            VersionPlace::Major => {
                self.major += 1;
                self.minor = 0;
                self.patch = 0;
            }
            VersionPlace::Minor => {
                self.minor += 1;
                self.patch = 0;
            }
            VersionPlace::Patch => {
                self.patch += 1;
            }
        }

        self
    }
}

fn generate() -> Result<(), String> {
    let root_path = workspace_root();
    let spec_path = root_path.join("support-api-spec.json");

    // Regenerate the OpenAPI spec from the API server itself, so the SDK and
    // CLI below are always derived from the canonical description.
    println!("generating spec");
    let output = Command::new("cargo")
        .args(["run", "--quiet", "-p", "support-api", "--", "describe"])
        .current_dir(&root_path)
        .output()
        .map_err(|e| format!("failed to run support-api describe: {}", e))?;
    if !output.status.success() {
        return Err(format!(
            "support-api describe failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }

    let file = File::open(&spec_path).unwrap();
    let spec = serde_json::from_reader(file).unwrap();
    let generator = Generator::build(
        GenerationSettings::default()
            .with_interface(progenitor::InterfaceStyle::Builder)
            .with_tag(TagStyle::Separate)
            .map_typespace_settings(|s| s.with_required_trait(TypespaceTrait::JsonSchema)),
        &spec,
    )
    .unwrap();

    println!("generating sdk");
    let code = generator.generate_sdk().into_stream().to_string();
    let contents = format_code(code);
    let out_path = root_path.join("support-sdk/src/generated/sdk.rs");
    std::fs::write(out_path, contents).unwrap();

    println!("generating cli");
    let code = generator
        .generate_cli("support_sdk")
        .into_stream()
        .to_string();
    let contents = format_code(["use support_sdk::*;", "", &code].join("\n"));
    let out_path = root_path.join("support-cli/src/generated/cli.rs");
    std::fs::write(out_path, contents).unwrap();

    println!("formatting rust sdk");
    Command::new("cargo")
        .args(["fmt"])
        .current_dir(&root_path)
        .output()
        .map_err(|err| err.to_string())?;

    // progenitor emits a few patterns clippy flags; fix them in place rather
    // than adding a blanket `#![allow(...)]`.
    println!("clippy --fix");
    let status = Command::new("cargo")
        .args([
            "clippy",
            "--fix",
            "--allow-dirty",
            "--allow-staged",
            "-p",
            "support-sdk",
            "-p",
            "support-cli",
        ])
        .current_dir(&root_path)
        .status()
        .map_err(|e| format!("failed to run cargo clippy --fix: {}", e))?;
    if !status.success() {
        return Err("cargo clippy --fix failed".to_string());
    }

    println!("Done.");
    Ok(())
}

fn format_code(code: String) -> String {
    let contents = format!(
        "// The contents of this file are generated; do not modify them.\n\n{}",
        code,
    );
    // Requires nightly rustfmt for format_strings, normalize_doc_attributes,
    // and wrap_comments options.
    let contents = rustfmt_wrapper::rustfmt_config(
        rustfmt_wrapper::config::Config {
            edition: Some(rustfmt_wrapper::config::Edition::Edition2024),
            max_width: Some(100),
            format_strings: Some(true),
            normalize_doc_attributes: Some(true),
            wrap_comments: Some(true),
            ..Default::default()
        },
        contents,
    )
    .unwrap();
    // Add newlines after end-braces at <= two levels of indentation. Rustfmt's
    // `blank_lines_lower_bound` is broken.
    let regex = regex::Regex::new(r#"(})(\n\s{0,8}[^} ])"#).unwrap();
    let contents = regex.replace_all(&contents, "$1\n$2");

    let regex = regex::Regex::new(r#"(\n\s*///)(\S)"#).unwrap();
    regex.replace_all(&contents, "$1 $2").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace_members(root: &Path) -> Vec<String> {
        let contents = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let parsed: toml::Table = contents.parse().unwrap();
        parsed["workspace"]["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|member| member.as_str().unwrap().to_string())
            .collect()
    }

    /// Every workspace member must inherit the workspace version, so that a single
    /// `cargo xtask bump` keeps the whole workspace on one version.
    #[test]
    fn package_versions_are_consistent() {
        let root = workspace_root();
        for package in workspace_members(&root) {
            let contents = fs::read_to_string(root.join(&package).join("Cargo.toml")).unwrap();
            let parsed: toml::Table = contents.parse().unwrap();
            let workspace = parsed["package"]["version"]
                .as_table()
                .and_then(|version| version.get("workspace"))
                .and_then(|workspace| workspace.as_bool());
            assert_eq!(
                workspace,
                Some(true),
                "{package} should use `version.workspace = true`"
            );
        }
    }
}
