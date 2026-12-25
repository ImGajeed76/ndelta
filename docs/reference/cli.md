---
title: CLI reference
description: Overview of ndelta CLI commands, argument syntax, size suffixes, I/O and overwrite rules, and shell completions.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/reference/cli
  type: reference
  applies_to:
    - ndelta >= 0.1
  language: en
  difficulty: intermediate
  time_estimate: 4m
  status: published
  aliases:
    - ndelta cli
    - ndelta commands
    - ndelta syntax
    - ndelta overwrites
  prev: ../explanation/known-issues.md
  next: ./cli/encode.md
---

# CLI reference

```text
ndelta <command> [options] ...
ndelta help [command]
ndelta --help | -h
ndelta --version | -V
```

## Reference pages

!!! cards { cols=2 }
    - [`ndelta encode`](./cli/encode.md){ icon=file-plus }
      Levels 0-6, streaming, tuning flags, history bounds, and layer disable switches.

    - [`ndelta decode`](./cli/decode.md){ icon=file-check }
      Single-base and history decoding, memory/output caps, and in-place safety.

    - [`ndelta info`](./cli/info.md){ icon=search }
      Fast header inspection without `BASE`, or full verification with `--decode`.

    - [Batch manifests (`--list`)](./cli/batch-manifests.md){ icon=list }
      TSV, JSONL, and JSON array formats, dependency ordering, and partial failures.

    - [JSON, environment, and exit codes](./cli/json-and-env.md){ icon=terminal }
      Exact `--json` schemas, `NDELTA_*` variables, color precedence, and exit status.

    - [Limits (`--limit`)](./limits.md){ icon=sliders }
      All 15 advanced encoder limits, defaults, ranges, and RAM/CPU trade-offs.

## Commands at a glance

| Command | Summary |
| --- | --- |
| [`encode`](./cli/encode.md) | Write a delta from `BASE` (or `EARLIER...` history) to `NEW`, or batch-encode with `--list`. |
| [`decode`](./cli/decode.md) | Rebuild `NEW` from `BASE` (or `EARLIER...` history) and `DELTA`, or batch-decode with `--list`. |
| [`info`](./cli/info.md) | Print delta size, rebuilt size, check status, layers, required features, and history depth. |
| `completions` | Print `bash`, `zsh`, or `fish` completions to stdout (hidden from overview help). |
| `manpage` | Print the `ndelta(1)` roff man page to stdout (hidden from overview help). |

## Option and value syntax

- **Long options** accept `--opt VALUE` or `--opt=VALUE`.
- **Short flags** `-q`, `-v`, and `-f` combine (`-qf`, `-vv`).
- **`--`** ends option parsing so filenames starting with `-` are treated as positional arguments.
- **`SIZE` values** accept a plain byte count or an integer with a case-insensitive 1024-based suffix: `K` (KiB), `M` (MiB), `G` (GiB), or `T` (TiB). IEC spellings such as `KiB` or `MiB` are rejected with exit `2`.
- **Cross-command flags:** passing a valid flag from another subcommand is accepted with a stderr `note:` (or `ndelta:` when stderr is not a terminal) unless `-q` is set, rather than exiting `2`.
- **Default output:** `encode` and `decode` print a summary line only when stderr is a terminal (or when `-v` is passed).

## Input, output, and overwrite rules

### Stdin, pipes, and stdout

| Stream | Allowed inputs / behavior |
| --- | --- |
| Stdin (`-`) | Allowed for `NEW` (`encode`, without `--stream`), `DELTA` (`decode`, `info`), and `--list FILE`. `BASE` and `EARLIER...` must always be files. |
| Named pipes & `<(cmd)` | Allowed for any input except `NEW` with `--stream` (which needs the exact byte length up front). Pipes are read to EOF rather than memory-mapped. |
| Stdout | Omitting `-o` writes to stdout when stdout is piped or redirected. Writing raw binary bytes to a TTY exits `2` unless `-o -` is passed explicitly. |

### Atomic writes and overwrites

- **Atomic writes:** Regular outputs normally write to `.ndelta-PID-R.tmp` in the target directory (`R` is 16 random hex digits, following symlinks and preserving permissions) and rename into place after inputs close. Temporary files are removed on error, panic, `SIGINT`, `SIGTERM`, or `SIGHUP`.
- **Read-only directory fallback:** If the target directory denies creating temporary files and an allowed overwrite (`-f`, or `y` at an interactive prompt) targets an existing writable file that is not also an input, `encode` and `decode` (including `--list -f`) fall back to writing that file in place. Non-regular outputs (`/dev/null`, FIFOs) always write in place.
- **Overwrite protection:** Without `-f`:
  - If the target regular file (or symlink target) already exists, `ndelta` prompts `[y/N]` on stderr only when both stdin and stderr are TTYs and no input is `-`. Otherwise (and always for `--list` items), it exits `1`.
  - If the target did not exist at startup, `ndelta` publishes it only if the path is still free at rename time; a file created there in the meantime is preserved and `ndelta` exits `1`.
  - Non-regular outputs overwrite without prompting.

### Multi-version histories

`EARLIER...` lists prior versions **oldest first**, interleaving full files and `-d DELTA` entries (for example `v1.txt -d d2.nd v3.txt NEW`). The encoder considers every version given within `--history-window` and `--history-bytes`, and a delta may reference up to `--history-refs` earlier versions at any distance.

## Completions and man page

`ndelta completions <shell>` and `ndelta manpage` write shell completion scripts and the `ndelta(1)` roff man page to stdout (`cargo install` installs only the binary).

??? note "Install shell completions"
    === "Bash"
        ```bash
        mkdir -p ~/.local/share/bash-completion/completions
        ndelta completions bash > ~/.local/share/bash-completion/completions/ndelta
        ```

        Automatic loading requires the `bash-completion` package. Otherwise, add `source ~/.local/share/bash-completion/completions/ndelta` to `~/.bashrc`.

    === "Zsh"
        Add this line after `autoload -Uz compinit && compinit` in `~/.zshrc`:

        ```bash
        source <(ndelta completions zsh)
        ```

        Then open a new shell (or run `source ~/.zshrc`).

    === "Fish"
        ```fish
        mkdir -p ~/.config/fish/completions
        ndelta completions fish > ~/.config/fish/completions/ndelta.fish
        ```

        Fish loads files in `~/.config/fish/completions/` automatically on the next shell.

??? note "Install or preview the man page"
    Install for your user so `man ndelta` works:

    ```bash
    mkdir -p ~/.local/share/man/man1
    ndelta manpage > ~/.local/share/man/man1/ndelta.1
    ```

    If `man` does not search `~/.local/share/man` automatically, add `export MANPATH="$HOME/.local/share/man:"` to your shell profile (the trailing colon preserves system man paths).

    Or preview it directly on Linux (`man-db`) without installing:

    ```bash
    ndelta manpage | man -l -
    ```
