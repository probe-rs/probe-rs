use std::collections::BTreeMap;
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
use crate::util::devices::DeviceFinder;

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
        inject_dynamic_completions(shell, &mut script);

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
/// Output will be one line per name of a device in the configuration file, and one line per probe with
/// its selector. In zsh, the full name of the probe follows as the description of the value.
pub fn list_probes(devices: &DeviceFinder, starts_with: &str, shell: Shell) -> Result<String> {
    // Several devices can have the same probe, and a device can match several probes.
    let mut values = BTreeMap::new();
    for device in devices.list() {
        if let Some(name) = &device.name {
            values.insert(name.clone(), device.probe().identifier.clone());
        }
        for entry in device.entries() {
            let selector = entry.info.transport.to_string();
            values.insert(selector, entry.info.identifier.clone());
        }
    }

    let mut output = String::new();
    for (value, description) in values {
        if !value.starts_with(starts_with) {
            continue;
        }
        if shell == Shell::Zsh {
            let value = escape_zsh_value(&value);
            let description = escape_zsh_value(&description);
            writeln!(output, "{value}[{description}]")?;
        } else if !value.contains(char::is_whitespace) {
            // The bash script would split the other values into words.
            writeln!(output, "{value}")?;
        }
    }
    Ok(output)
}

/// Escapes the characters that have a meaning in an argument of zsh's `_values`.
fn escape_zsh_value(text: &str) -> String {
    let mut escaped = String::new();
    for c in text.chars() {
        if matches!(c, '\\' | ':' | '[' | ']' | '(' | '*' | '!') {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

/// Inject the dynamic completion portion.
fn inject_dynamic_completions(shell: Shell, script: &mut String) {
    match shell {
        Shell::Zsh => inject_dynamic_zsh_script(script),
        Shell::Bash => inject_dynamic_bash_script(script),
        _ => {}
    }
}

/// Inject the dynamic completion portion of the bash script.
fn inject_dynamic_bash_script(script: &mut String) {
    // clap_complete gives a command with a hyphen in its name two different identifiers, so that no
    // subcommand is completed.
    *script = script.replace("probe__subcmd__rs", "probe__rs");

    // Bash replaces only the last word, `$2`. It is a part of the value if bash splits words at `:`,
    // and contains the option if bash does not split words at `=`.
    let complete_value = format!(
        r#"    local line="${{COMP_LINE:0:COMP_POINT}}"
    if [[ $line =~ [[:space:]]--(probe|chip)[[:space:]=]+([^[:space:]]*)$ ]]; then
        local value="${{BASH_REMATCH[2]#[\"\']}}"
        COMPREPLY=($({BIN_NAME} complete --shell bash ${{BASH_REMATCH[1]}}-list "$value"))
        if [[ $2 == *"$value" ]]; then
            local option="${{2%"$value"}}"
            COMPREPLY=("${{COMPREPLY[@]/#/$option}}")
        else
            COMPREPLY=("${{COMPREPLY[@]#"${{value%"$2"}}"}}")
        fi
        return 0
    fi

"#
    );
    let start = r#"    for i in "${COMP_WORDS"#;
    *script = script.replace(start, &format!("{complete_value}{start}"));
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

        let path = dir.home_dir().join(".zfunc").join(file_name);
        write_script(&path, script)?;
        let zdotdir = std::env::var_os("ZDOTDIR").map(PathBuf::from);
        let zdotdir = zdotdir.unwrap_or_else(|| dir.home_dir().to_path_buf());
        update_zshrc(&zdotdir.join(".zshrc"));
        Ok(())
    }
}

/// Adds the completion function to this `.zshrc`, if the file does not mention `.zfunc` yet.
fn update_zshrc(path: &Path) {
    // An earlier `compinit` did not see `.zfunc`. To run it again is slow, so register the function.
    const SETUP: &str = "\
# Completion of probe-rs
fpath=(~/.zfunc $fpath)
(( $+functions[compdef] )) || { autoload -Uz compinit && compinit }
autoload -Uz _probe-rs && compdef _probe-rs probe-rs
";
    let file = path.display();
    let zshrc = std::fs::read(path).unwrap_or_default();
    let zshrc = String::from_utf8_lossy(&zshrc);
    if zshrc.contains(SETUP) {
        return;
    }
    if zshrc.contains(".zfunc") {
        eprintln!("{file} already mentions .zfunc. If the completion does not work, use:");
        eprintln!("{SETUP}");
        return;
    }

    let result = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| std::io::Write::write_all(&mut file, format!("\n{SETUP}").as_bytes()));
    match result {
        Ok(()) => eprintln!("Added the completion to {file}. Please reload your zsh."),
        Err(e) => {
            eprintln!("Failed to update {file}: {e}");
            eprintln!("Please add the following lines manually:");
            eprintln!("{SETUP}");
        }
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
    use crate::util::devices::tests::{finder, probe, with_interface};
    use std::collections::BTreeSet;
    use std::thread::Builder;

    #[test]
    fn probes_are_completed_with_their_interface() {
        let [first, second] = [2, 5].map(|interface| with_interface(probe(1, "A", 1), interface));
        let devices = finder(vec![first, second, probe(1, "B", 2)], "");
        let complete = |input| list_probes(&devices, input, Shell::Bash).unwrap();

        assert_eq!(complete(""), "0012:0001-2:A\n0012:0001-5:A\n0012:0001:B\n");
        assert_eq!(complete("0012:0001-5"), "0012:0001-5:A\n");
    }

    #[test]
    fn configured_devices_and_their_probes_are_completed_once() {
        // Interface 9 is listed only for a device that selects it.
        let [listed, hidden] = [5, 9].map(|interface| with_interface(probe(1, "A", 1), interface));
        let devices = r#"
            listed.probe = "0012:0001-5"
            hidden.probe = "0012:0001-9"
            "0012:0002:B".probe = "0012:0002:B"
        "#;
        let devices = finder(vec![listed, hidden, probe(2, "B", 2)], devices);

        let complete = |input| list_probes(&devices, input, Shell::Bash).unwrap();
        assert_eq!(
            complete(""),
            "0012:0001-5:A\n0012:0001-9:A\n0012:0002:B\nhidden\nlisted\n"
        );
        assert_eq!(complete("li"), "listed\n");
    }

    #[test]
    fn a_device_name_is_completed_once() {
        let devices = "\"(my: board\".probe = \"0012:0001\"\nany.probe = \"0012:0001\"";
        let devices = finder(vec![probe(1, "A", 1), probe(1, "B", 2)], devices);
        let complete = |shell| list_probes(&devices, "", shell).unwrap();

        // Bash cannot complete a name with a space.
        assert_eq!(complete(Shell::Bash), "0012:0001:A\n0012:0001:B\nany\n");
        let zsh = complete(Shell::Zsh);
        assert_eq!(zsh.lines().count(), 4);
        assert!(zsh.starts_with("\\(my\\: board[Mock probe]\n"));
    }

    #[test]
    fn zsh_gets_escaped_selectors_with_a_description() {
        let mut probe = probe(1, "[A]", 1);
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
            inject_dynamic_completions(shell, &mut script);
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
            .map(|call| call[1].replace("${BASH_REMATCH[1]}", "probe"))
            .collect::<BTreeSet<_>>();
        assert_eq!(calls.len(), 3);
        for call in calls {
            let arguments = call.split(' ').skip(1).chain([""]);
            let command = Cmd::command().no_binary_name(true);
            assert!(command.try_get_matches_from(arguments).is_ok(), "{call}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn bash_completes_values_however_it_splits_them() {
        let script = script(Shell::Bash);
        // The typed option, its last word as bash splits it, and the completed option.
        for (typed, word, expected) in [
            ("--probe ", "", "--probe 0483:374b"),
            ("--probe 04", "04", "--probe 0483:374b"),
            ("--probe 0483:", "", "--probe 0483:374b"),
            ("--probe 0483:37", "37", "--probe 0483:374b"),
            ("--probe 0483:37", "0483:37", "--probe 0483:374b"),
            ("--probe \"0483:37", "0483:37", "--probe \"0483:374b"),
            ("--probe=0483:37", "37", "--probe=0483:374b"),
            ("--probe=0483:37", "--probe=0483:37", "--probe=0483:374b"),
        ] {
            let test = format!(
                r#"{script}
probe-rs() {{ [[ $4 == probe-list && 0483:374b == "$5"* ]] && echo 0483:374b; }}
COMP_LINE='probe-rs info {typed}'
COMP_POINT=${{#COMP_LINE}}
_probe__rs probe-rs '{word}' ''
echo "${{COMPREPLY[@]}}""#
            );
            let file = tempfile::NamedTempFile::new().unwrap();
            std::fs::write(file.path(), test).unwrap();
            let mut bash = std::process::Command::new("bash");
            let output = bash.arg(file.path()).output().unwrap();
            let completed = String::from_utf8(output.stdout).unwrap();

            let before = typed.strip_suffix(word).unwrap();
            assert_eq!(format!("{before}{}", completed.trim_end()), expected);
        }
    }

    #[test]
    fn zfunc_is_added_to_zshrc_once() {
        let home = tempfile::tempdir().unwrap();
        let zshrc = home.path().join(".zshrc");
        for _ in 0..2 {
            update_zshrc(&zshrc);
            let content = std::fs::read_to_string(&zshrc).unwrap();
            assert_eq!(content.matches("fpath=(~/.zfunc $fpath)").count(), 1);
        }

        let own_setup = "fpath+=~/.zfunc\ncompinit\n";
        std::fs::write(&zshrc, own_setup).unwrap();
        update_zshrc(&zshrc);
        assert_eq!(std::fs::read_to_string(&zshrc).unwrap(), own_setup);
    }
}
