//! Completion as the user of a shell gets it, for the tests of both programs.

use std::{
    collections::BTreeSet,
    fs,
    io::{self, Write},
    mem,
    path::Path,
    process::{Command, Stdio},
};

/// Prints the replies to each argument, one per line, and then an empty line.
const BASH: &str = r#"
    source <("$PROGRAM" self completion bash)
    registered=$(complete -p "$NAME")
    registered=${registered#*-F }
    for line; do
        # bash also ends a word at an equals sign.
        read -ra COMP_WORDS <<< "${line//=/ = }"
        [[ $line == *' ' ]] && COMP_WORDS+=("")
        COMP_CWORD=$((${#COMP_WORDS[@]} - 1))
        COMPREPLY=()
        ${registered%% *} "$NAME" "${COMP_WORDS[COMP_CWORD]}" "${COMP_WORDS[COMP_CWORD-1]}"
        printf '%s\n' "${COMPREPLY[@]}" | sed '/^$/d'
        # What bash does if the function has no reply.
        [[ ${#COMPREPLY[@]} == 0 ]] && compgen -f -- "${COMP_WORDS[COMP_CWORD]}"
        echo
    done
"#;

const FISH: &str = r#"
    $PROGRAM self completion fish | source
    for line in $argv
        complete -C $line | string replace -r '\t.*' ''
        echo
    end
"#;

/// zsh completes only in a terminal, so it runs in one of its own. There,
/// `compadd` gets all candidates and also writes those that match to a file.
const ZSH: &str = r#"
    zmodload zsh/zpty || exit
    "$PROGRAM" self completion zsh > "_$NAME"
    : > replies
    cat > setup <<'END'
        PROMPT= fpath=($PWD $fpath)
        autoload -Uz compinit && compinit -u -D
        compadd() {
            local -a matching
            if [[ " $* " != *" -"[OAD]" "* ]]; then
                builtin compadd -A matching "$@"
                (( $#matching )) && print -rl -- $matching >> $HOME/replies
            fi
            builtin compadd "$@"
        }
        record-replies() { zle complete-word; print >> $HOME/replies }
        zle -N record-replies
        bindkey '^I' record-replies
        bindkey '^U' kill-whole-line
        print >> $HOME/replies
END
    # Waits until the shell has added that many empty lines.
    wait-for() {
        repeat 1000; do
            (( $(grep -c '^$' replies) >= $1 )) && return
            zpty -r -t shell > /dev/null
            sleep 0.01
        done
        print -u2 "zsh does not answer"
        exit 1
    }
    zpty shell zsh -f -i
    zpty -w shell 'source ./setup'
    wait-for 1
    for (( index = 1; index <= $#; index++ )); do
        zpty -w -n shell $'\x15'"$argv[index]"$'\t'
        wait-for $(( index + 1 ))
    done
    sed 1d replies
"#;

/// Lets a shell complete the last word of each line, in a directory with the
/// file `synthetic.h5` and the directory `synthetic-session`. Gives nothing if
/// the shell is not installed.
fn completed(shell: &str, program: &str, lines: &[&str]) -> Option<Vec<BTreeSet<String>>> {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("synthetic.h5"), "").unwrap();
    fs::create_dir(home.path().join("synthetic-session")).unwrap();
    let name = Path::new(program).file_name().unwrap().to_str().unwrap();
    let mut command = Command::new(shell);
    match shell {
        "bash" => command.args(["--norc", "-c", BASH, "bash"]),
        "fish" => command.args(["--no-config", "-c", FISH]),
        "zsh" => command.args(["-f", "-c", ZSH, "zsh"]),
        _ => panic!("no test for {shell}"),
    };
    let output = command
        .args(lines.iter().map(|line| format!("{name} {line}")))
        .env("PROGRAM", program)
        .env("NAME", name)
        .env("HOME", home.path())
        .env("TERM", "xterm")
        .current_dir(home.path())
        .stdin(Stdio::null())
        .output();
    let output = match output {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // The macros would hide this in a test that succeeds.
            let note = format!("skipped: {shell} is not installed\n");
            io::stderr().write_all(note.as_bytes()).unwrap();
            return None;
        }
        output => output.unwrap(),
    };
    let errors = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success() && errors.is_empty(), "{errors}");
    let replies = String::from_utf8(output.stdout).unwrap();
    let mut finished = Vec::new();
    let mut current = BTreeSet::new();
    for reply in replies.lines() {
        if reply.is_empty() {
            finished.push(mem::take(&mut current));
        } else {
            // Shells mark a directory or an option with a value in several ways,
            // and some repeat the option before a value.
            let reply = reply.trim_end_matches(['/', '=', ' ']);
            let value = reply.rsplit_once('=').map_or(reply, |(_, value)| value);
            current.insert(value.to_owned());
        }
    }
    Some(finished)
}

/// What must be among the replies to a line, and what must not.
pub type Expected<'a> = (&'a str, &'a [&'a str], &'a [&'a str]);

/// Compares the replies of all shells that are installed.
pub fn check(program: &str, expected: &[Expected]) {
    let lines: Vec<_> = expected.iter().map(|(line, ..)| *line).collect();
    for shell in ["bash", "zsh", "fish"] {
        let Some(replies) = completed(shell, program, &lines) else {
            continue;
        };
        assert_eq!(replies.len(), lines.len(), "{shell}: {replies:?}");
        for ((line, present, absent), replies) in expected.iter().zip(replies) {
            let has = |word: &&str| replies.contains(*word);
            assert!(
                present.iter().all(has) && !absent.iter().any(has),
                "{shell}: {line:?} gives {replies:?}"
            );
        }
    }
}
