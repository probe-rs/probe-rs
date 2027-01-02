use std::path::PathBuf;
use std::{fmt::Write, path::Path};

use anyhow::{Context, Result, anyhow};
use clap::CommandFactory;
use clap_complete::{
    Generator, Shell, generate,
    shells::{Bash, Fish, PowerShell, Zsh},
};
use probe_rs::config::Registry;

use crate::Cli;
use crate::util::devices::{Device, DeviceFinder};

const BIN_NAME: &str = "probe-rs";

/// Install and complete autocomplete scripts
#[derive(clap::Parser)]
#[clap(verbatim_doc_comment)]
pub struct Cmd {
    #[clap(long)]
    shell: Option<Shell>,
    #[clap(subcommand)]
    kind: CompleteKind,
}

impl Cmd {
    /// Run the correct subcommand.
    pub fn run(&self, devices: &DeviceFinder) -> Result<()> {
        let shell = self
            .shell
            .or_else(Shell::from_env)
            .ok_or_else(|| anyhow!("The current shell could not be determined. Please specify a shell with the --shell argument."))?;

        match &self.kind {
            CompleteKind::Install { manual } => {
                self.install(shell, *manual)?;
            }
            CompleteKind::ProbeList { input } => {
                self.probe_list(devices, input, shell)?;
            }
            CompleteKind::ChipList { input } => {
                self.chips_list(input)?;
            }
        };

        Ok(())
    }

    /// Installs the autocompletion script for the currently active shell.
    ///
    /// If the shell cannot be determined or the auto-install is not implemented yet,
    /// the function prints the script with instructions for the user.
    pub fn install(&self, shell: Shell, manual: bool) -> Result<()> {
        let mut command = <Cli as CommandFactory>::command();
        let path: PathBuf = std::env::args_os().next().unwrap().into();
        let name = path.file_name().unwrap().to_str().unwrap();
        command = command.name("probe-rs");
        let mut script = Vec::<u8>::new();
        generate(shell, &mut command, name, &mut script);
        let mut script = String::from_utf8_lossy(&script).to_string();
        inject_dynamic_completions(shell, &mut script)?;

        let file_name = shell.file_name(BIN_NAME);

        if manual {
            println!("{script}");
            return Ok(());
        }

        match shell {
            Shell::Zsh => {
                Zsh.install(&file_name, &script)?;
            }
            Shell::Fish => {
                Fish.install(&file_name, &script)?;
            }
            Shell::Bash => {
                Bash.install(&file_name, &script)?;
            }
            Shell::PowerShell => {
                PowerShell.install(&file_name, &script)?;
            }
            shell => {
                println!("{script}");
                eprintln!("{shell} does not have automatic install support yet.");
                eprintln!("Please install the script above in the appropriate location.");
            }
        }

        Ok(())
    }

    /// List all the found probes in a format the shell autocompletion understands.
    fn probe_list(&self, devices: &DeviceFinder, input: &str, shell: Shell) -> Result<()> {
        println!("{}", list_probes(devices, input, shell)?);
        Ok(())
    }

    /// List all the found chips in a format the shell autocompletion understands.
    fn chips_list(&self, input: &str) -> Result<()> {
        println!("{}", list_chips(input)?);
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, clap::Subcommand)]
#[clap(verbatim_doc_comment)]
pub enum CompleteKind {
    /// Installs the autocomplete script for the correct shell.
    Install {
        /// Just print the script to stdout if this flag is active.
        ///
        /// This is useful for packaging probe-rs for installers that have their
        /// own autocomplete packaging mechanisms.
        #[clap(short, long)]
        manual: bool,
    },
    /// Lists the probes that are currently plugged in in a way that the shell understands.
    ProbeList {
        /// The already entered user input that will be used to filter the list.
        #[clap()]
        input: String,
    },
    /// Lists the chips in a way that the shell understands.
    ChipList {
        /// The already entered user input that will be used to filter the list.
        #[clap()]
        input: String,
    },
}

/// Lists all the chips that are available for autocompletion to read.
///
/// Output will be one line per chip and print the full name probe-rs expects.
pub fn list_chips(starts_with: &str) -> Result<String> {
    let mut output = String::new();
    for family in Registry::from_builtin_families().families() {
        for variant in family.variants() {
            if variant.name.starts_with(starts_with) {
                writeln!(output, "{}", variant.name)?;
            }
        }
    }
    Ok(output)
}

/// Lists all the probes that are available for autocompletion to read.
/// This are all the probes that are currently connected.
///
/// Output will be one line per probe and print the probe selector. In zsh, the full name follows as the
/// description of the value.
pub fn list_probes(devices: &DeviceFinder, starts_with: &str, shell: Shell) -> Result<String> {
    let mut output = String::new();
    let devices = devices.find(None);
    for entry in devices.iter().flat_map(Device::entries) {
        let probe = &entry.info;
        let selector = probe.transport.to_string();
        if !selector.starts_with(starts_with) {
            continue;
        }
        if shell == Shell::Zsh {
            let selector = escape_zsh_value(&selector);
            let description = escape_zsh_value(&probe.identifier);
            writeln!(output, "{selector}[{description}]")?;
        } else {
            writeln!(output, "{selector}")?;
        }
    }
    Ok(output)
}

/// Escapes the characters that separate the parts of an argument of zsh's `_values`.
fn escape_zsh_value(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        if matches!(c, '\\' | ':' | '[' | ']') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Inject the dynamic completion portion.
fn inject_dynamic_completions(shell: Shell, script: &mut String) -> Result<(), anyhow::Error> {
    match shell {
        Shell::Zsh => {
            inject_dynamic_zsh_script(script);
        }
        Shell::Bash => {
            inject_dynamic_bash_script(script)?;
        }
        _ => {}
    }
    Ok(())
}

/// Inject the dynamic completion portion of the bash script.
fn inject_dynamic_bash_script(script: &mut String) -> Result<(), anyhow::Error> {
    // clap_complete gives a command with a hyphen in its name two different identifiers, so that no
    // subcommand is completed.
    *script = script.replace("probe__subcmd__rs", "probe__rs");
    dynamic_complete_bash_attribute(script, "chip-list", r#"\-\-chip"#)?;
    dynamic_complete_bash_attribute(script, "probe-list", r#"\-\-probe"#)?;
    Ok(())
}

/// Inject the dynamic completion portion of a single selector for bash.
fn dynamic_complete_bash_attribute(
    script: &mut String,
    command: &str,
    arg: &str,
) -> Result<(), anyhow::Error> {
    let re = regex::Regex::new(&format!(
        r#"(?s)({arg}\)\n *COMPREPLY=\(\$\()compgen \-f( "\$\{{cur\}}"\)\))"#
    ))?;
    *script = re
        .replace_all(
            script,
            &format!(r#"${{1}}{BIN_NAME} complete --shell bash {command}$2"#),
        )
        .into();
    Ok(())
}

/// Inject the dynamic completion portion of the ZSH script.
fn inject_dynamic_zsh_script(script: &mut String) {
    let functions = format!(
        "{}\n{}",
        dynamic_complete_zsh_attribute("chip_list", "chip-list"),
        dynamic_complete_zsh_attribute("probe_list", "probe-list")
    );
    // A sourced script runs only the other branch of this `if`.
    let start = r#"if [ "$funcstack[1]""#;
    *script = script.replace(start, &format!("{functions}\n{start}"));
    replace_zsh_complete_types(script, "PROBE", "probe_list");
    replace_zsh_complete_types(script, "CHIP", "chip_list");
}

/// Injects a ZSH function for listing all possible values for a selector value.
///
/// Required in conjunction with [`replace_zsh_complete_types`].
fn dynamic_complete_zsh_attribute(fn_name: &str, command: &str) -> String {
    format!(
        r#"(( $+functions[_{BIN_NAME}_{fn_name}] )) ||
        _{BIN_NAME}_{fn_name}() {{
            array_of_lines=("${{(@f)$({BIN_NAME} complete --shell zsh {command} "" )}}")
            [[ -n "$array_of_lines" ]] && _values 'flags' $array_of_lines
        }}"#
    )
}

/// Replaces the flag selectors with the functions injected with [`dynamic_complete_zsh_attribute`].
fn replace_zsh_complete_types(script: &mut String, selector: &str, fn_name: &str) {
    *script = script.replace(
        &format!(":{selector}:_default"),
        &format!(":{selector}:_{BIN_NAME}_{fn_name}"),
    );
}

trait ShellExt {
    fn install(&self, file_name: &str, script: &str) -> Result<()>;
}

impl ShellExt for Zsh {
    fn install(&self, file_name: &str, script: &str) -> Result<()> {
        let Some(dir) = directories::UserDirs::new() else {
            println!("{script}");
            eprintln!("The user home directory could not be located.");
            eprintln!("Write the script to ~/.zfunc/{file_name}");
            eprintln!("Install the autocompletion by reloading the zsh");
            return Ok(());
        };

        let zfunc = dir.home_dir().join(".zfunc");
        let path = zfunc.join(file_name);
        write_script(&path, script)?;
        use std::io::Write;

        // Check if .zfunc is in FPATH
        if let Ok(fpath) = std::env::var("FPATH")
            && !fpath.split(':').any(|p| Path::new(p) == zfunc)
        {
            let zshrc_path = dir.home_dir().join(".zshrc");
            let export_cmd = r#"
# Add .zfunc to FPATH for autocompletion
export FPATH="$HOME/.zfunc:$FPATH"
"#;
            let result = std::fs::OpenOptions::new()
                .append(true)
                .open(&zshrc_path)
                .and_then(|mut file| writeln!(file, "{export_cmd}"))
                .context("Failed to update .zshrc with FPATH");

            match result {
                Ok(_) => eprintln!("Added .zfunc to FPATH in .zshrc. Please reload your zsh."),
                Err(e) => {
                    eprintln!("Error: {e}");
                    eprintln!("Please add the following line to your .zshrc manually:");
                    eprintln!("{export_cmd}");
                }
            }
        }

        Ok(())
    }
}

impl ShellExt for Fish {
    fn install(&self, file_name: &str, script: &str) -> Result<()> {
        let xdg_config = match std::env::var("XDG_DATA_HOME") {
            Ok(s) => PathBuf::from(s),
            Err(_) => {
                let Some(dir) = directories::UserDirs::new() else {
                    println!("{script}");
                    eprintln!("The user home directory could not be located.");
                    eprintln!(
                        "Write the script to ~/.local/share/fish/vendor_completions.d/{file_name}"
                    );
                    return Ok(());
                };

                dir.home_dir().join(".local").join("share")
            }
        };

        let path = xdg_config
            .join("fish")
            .join("vendor_completions.d")
            .join(file_name);
        write_script(&path, script)
    }
}

impl ShellExt for Bash {
    fn install(&self, file_name: &str, script: &str) -> Result<()> {
        const DEST: &str = ".local/share/bash-completion/completions/";
        let Some(dir) = directories::UserDirs::new() else {
            println!("{script}");
            eprintln!("The user home directory could not be located.");
            eprintln!("Write the script to ~/{DEST}/{file_name}");
            eprintln!("Install the autocompletion by reloading the bash");
            return Ok(());
        };

        let path = dir.home_dir().join(DEST).join(file_name);
        write_script(&path, script)
    }
}

impl ShellExt for PowerShell {
    fn install(&self, file_name: &str, script: &str) -> Result<()> {
        let Some(dir) = directories::UserDirs::new() else {
            println!("{script}");
            eprintln!("The user home directory could not be located.");
            eprintln!("Write the script to ~\\Documents\\WindowsPowerShell\\{file_name}");
            eprintln!(
                "Install the autocompletion with `Import-Module ~\\Documents\\WindowsPowerShell\\{file_name}`"
            );
            return Ok(());
        };
        let path = dir
            .home_dir()
            .join("Documents")
            .join("WindowsPowerShell")
            .join(file_name);
        eprintln!(
            "Install the autocompletion with `Import-Module {}`",
            path.display()
        );
        write_script(&path, script)
    }
}

fn write_script(path: &Path, script: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.exists()
        && let Err(e) = std::fs::create_dir_all(parent).context("Failed to create directory")
    {
        println!("{script}");
        eprintln!("Creating the parent directories failed: {e}");
        eprintln!(
            "Please create the parent directories and write the above script to {} manually",
            path.display()
        );
        return Err(e);
    }

    let res = std::fs::write(path, script);
    if res.is_err() {
        println!("{script}");
        eprintln!("Writing the autocompletion script failed");
        eprintln!(
            "Please write the above script to {} manually",
            path.display()
        );
    }

    res.context("Writing the script failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::devices::tests::{finder, probe};
    use std::collections::BTreeSet;
    use std::thread::Builder;

    #[test]
    fn probes_are_completed_with_their_interface() {
        let probes = [("A", Some(2)), ("A", Some(5)), ("B", None)];
        let probes = probes.map(|(serial, interface)| probe(1, serial, interface));
        let devices = finder(probes.to_vec(), "");
        let complete = |input| list_probes(&devices, input, Shell::Bash).unwrap();

        assert_eq!(complete(""), "0012:0001-2:A\n0012:0001-5:A\n0012:0001:B\n");
        assert_eq!(complete("0012:0001-5"), "0012:0001-5:A\n");
    }

    #[test]
    fn zsh_gets_escaped_selectors_with_a_description() {
        let mut probe = probe(1, "[A]", None);
        probe.identifier = "Mock: [1]".to_owned();
        let devices = finder(vec![probe], "");

        let completions = list_probes(&devices, "", Shell::Zsh).unwrap();
        assert_eq!(completions.trim_end(), r"0012\:0001\:\[A\][Mock\: \[1\]]");
    }

    fn script(shell: Shell) -> String {
        // The command line needs more stack than a test thread has.
        let generate_script = move || {
            let mut script = Vec::new();
            generate(shell, &mut Cli::command(), BIN_NAME, &mut script);
            let mut script = String::from_utf8(script).unwrap();
            inject_dynamic_completions(shell, &mut script).unwrap();
            script
        };
        let thread = Builder::new().stack_size(16 << 20).spawn(generate_script);
        thread.unwrap().join().unwrap()
    }

    #[test]
    fn the_zsh_script_completes_probes_and_chips() {
        let script = script(Shell::Zsh);
        for (option, command) in [("PROBE", "probe"), ("CHIP", "chip")] {
            assert!(script.contains(&format!(":{option}:_probe-rs_{command}_list")));
            assert!(!script.contains(&format!(":{option}:_default")));

            // The functions exist also if the script is sourced.
            let (top_level, _) = script.split_once("if [ \"$funcstack[1]\"").unwrap();
            assert!(top_level.contains(&format!("_probe-rs_{command}_list() {{")));
        }
    }

    #[test]
    fn the_bash_script_completes_the_options_of_subcommands() {
        let script = script(Shell::Bash);
        let info = "probe__rs__subcmd__info";
        assert!(script.contains(&format!("cmd=\"{info}\"")));
        assert!(script.contains(&format!("\n        {info})")));
    }

    #[test]
    fn the_scripts_call_valid_commands() {
        let calls = [Shell::Bash, Shell::Zsh].map(script).concat();
        let calls = regex::Regex::new(r#"\$\(probe-rs (complete .*?) ""#)
            .unwrap()
            .captures_iter(&calls)
            .map(|call| call[1].to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(calls.len(), 4);
        for call in calls {
            let arguments = call.split(' ').skip(1).chain([""]);
            let command = Cmd::command().no_binary_name(true);
            assert!(command.try_get_matches_from(arguments).is_ok(), "{call}");
        }
    }
}
