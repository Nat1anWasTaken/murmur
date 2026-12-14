//! `mur skill install`: install murmur's agent skill (`skills/murmur` in the
//! repository) with the `skills` CLI from npm, so coding agents know how to
//! read the transcript over MCP or with `mur`. `mur skill show` prints it.

use std::process::Command;

/// Where the skill is published.
pub const REPO: &str = "Nat1anWasTaken/murmur";
/// The skill's name, from its SKILL.md.
pub const NAME: &str = "murmur";
/// The skill as this version ships it.
const SKILL_MD: &str = include_str!("../skills/murmur/SKILL.md");

const HELP: &str = "Usage: mur skill install [--ref REF] [skills add options]
       mur skill show

`mur skill show` prints the skill (its SKILL.md), so an agent can read how to
use murmur without installing anything.

Install the murmur agent skill, which teaches coding agents (Claude Code,
Codex, Cursor, ...) to read the live transcript through murmur's MCP tools, or
with `mur transcript` when those aren't connected.

This runs `npx skills add` from the skills CLI (https://skills.sh), so it
needs Node.js. The skill comes from the murmur repository at the release tag
of this version, so it describes the commands this `mur` has.

  --ref REF   Install from another git ref, such as main
  -h, --help  Show this help

Other options go to `skills add` as they are. Without them it asks which
agents to install for and whether to install for this project or for you:
  -g, --global           Install for your user instead of this project
  -a, --agent AGENT...   Install for these agents, such as claude-code, codex
  -y, --yes              Don't ask

Example:
    mur skill install -g -a claude-code -y";

#[derive(Debug, PartialEq)]
enum Parsed {
    Help,
    Show,
    Install { git_ref: String, rest: Vec<String> },
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    match args.split_first() {
        None => Ok(Parsed::Help),
        Some((a, _)) if a == "-h" || a == "--help" => Ok(Parsed::Help),
        Some((a, rest)) if a == "install" => parse_install(rest),
        Some((a, rest)) if a == "show" => match rest {
            [] => Ok(Parsed::Show),
            [h] if h == "-h" || h == "--help" => Ok(Parsed::Help),
            [other, ..] => Err(format!("unknown argument for `mur skill show`: {other}")),
        },
        Some((other, _)) => Err(format!("unknown command: mur skill {other}")),
    }
}

fn parse_install(args: &[String]) -> Result<Parsed, String> {
    let mut git_ref = format!("v{}", env!("CARGO_PKG_VERSION"));
    let mut rest = vec![];
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "--ref" => git_ref = it.next().filter(|v| !v.is_empty()).ok_or("--ref needs a git ref, such as main")?.clone(),
            _ if a.starts_with("--ref=") => {
                git_ref = a["--ref=".len()..].to_string();
                if git_ref.is_empty() {
                    return Err("--ref needs a git ref, such as main".into());
                }
            }
            "-s" | "--skill" => return Err(format!("{a} isn't needed: this installs the {NAME} skill")),
            _ => rest.push(a.clone()),
        }
    }
    Ok(Parsed::Install { git_ref, rest })
}

/// Arguments for `npx`.
fn npx_args(git_ref: &str, rest: &[String]) -> Vec<String> {
    let mut v: Vec<String> = ["--yes", "skills", "add"].map(String::from).into();
    v.push(format!("{REPO}#{git_ref}"));
    v.extend(["--skill".into(), NAME.into()]);
    v.extend(rest.iter().cloned());
    v
}

fn npx() -> &'static str {
    if cfg!(windows) { "npx.cmd" } else { "npx" }
}

/// Runs `mur skill ...` and returns the exit code.
pub fn run(args: &[String]) -> i32 {
    let (git_ref, rest) = match parse(args) {
        Ok(Parsed::Help) => {
            println!("{HELP}");
            return 0;
        }
        Ok(Parsed::Show) => {
            print!("{SKILL_MD}");
            return 0;
        }
        Ok(Parsed::Install { git_ref, rest }) => (git_ref, rest),
        Err(e) => {
            eprintln!("mur: {e}\n\nRun `mur skill --help` for usage.");
            return 2;
        }
    };
    let args = npx_args(&git_ref, &rest);
    let shown = format!("npx {}", args.iter().map(|a| shell_quote(a)).collect::<Vec<_>>().join(" "));
    eprintln!("mur: running {shown}");
    match Command::new(npx()).args(&args).status() {
        Ok(s) if s.success() => 0,
        Ok(s) => {
            if git_ref.starts_with('v') {
                eprintln!(
                    "mur: installing the skill failed. If {REPO} has no {git_ref} release with the skill yet, \
                     try `mur skill install --ref main`."
                );
            }
            s.code().unwrap_or(1)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("mur: `npx` wasn't found. Install Node.js (https://nodejs.org), then run `mur skill install` again.");
            1
        }
        Err(e) => {
            eprintln!("mur: couldn't run npx: {e}");
            1
        }
    }
}

/// Quotes an argument for display, so the printed command can be pasted.
fn shell_quote(a: &str) -> String {
    if !a.is_empty() && a.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@+,".contains(c)) {
        a.to_string()
    } else {
        format!("'{}'", a.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Parsed, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn install_pins_this_version_and_passes_options_through() {
        let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(p(&["install"]), Ok(Parsed::Install { git_ref: tag.clone(), rest: vec![] }));
        assert_eq!(
            p(&["install", "-g", "-a", "claude-code", "codex", "-y"]),
            Ok(Parsed::Install { git_ref: tag, rest: strings(&["-g", "-a", "claude-code", "codex", "-y"]) })
        );
        assert_eq!(p(&["install", "--ref", "main"]), Ok(Parsed::Install { git_ref: "main".into(), rest: vec![] }));
        assert_eq!(p(&["install", "--ref=main", "-g"]), Ok(Parsed::Install { git_ref: "main".into(), rest: strings(&["-g"]) }));
        assert!(p(&["install", "--ref"]).is_err());
        assert!(p(&["install", "--ref="]).is_err());
        assert!(p(&["install", "--skill", "other"]).is_err());
    }

    #[test]
    fn help_and_unknown_commands() {
        assert_eq!(p(&[]), Ok(Parsed::Help));
        assert_eq!(p(&["--help"]), Ok(Parsed::Help));
        assert_eq!(p(&["install", "-h"]), Ok(Parsed::Help));
        assert_eq!(p(&["show"]), Ok(Parsed::Show));
        assert!(p(&["show", "extra"]).is_err());
        assert!(p(&["uninstall"]).is_err());
    }

    #[test]
    fn runs_skills_add_for_the_murmur_skill() {
        assert_eq!(
            npx_args("v1.2.3", &strings(&["-g"])),
            strings(&["--yes", "skills", "add", "Nat1anWasTaken/murmur#v1.2.3", "--skill", "murmur", "-g"])
        );
        assert_eq!(shell_quote("Nat1anWasTaken/murmur#main"), "'Nat1anWasTaken/murmur#main'");
        assert_eq!(shell_quote("-g"), "-g");
    }

    #[test]
    fn the_skill_in_the_repository_has_this_name() {
        // By lines, since a Windows checkout may give the file CRLF endings.
        let names = |md: &str| {
            let mut lines = md.lines();
            lines.next() == Some("---") && lines.take_while(|l| *l != "---").any(|l| l == format!("name: {NAME}"))
        };
        let lf = SKILL_MD.replace("\r\n", "\n");
        assert!(names(&lf), "frontmatter names the skill {NAME}");
        assert!(names(&lf.replace('\n', "\r\n")), "with CRLF line endings too");
    }
}
