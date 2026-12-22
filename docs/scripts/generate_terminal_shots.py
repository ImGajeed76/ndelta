#!/usr/bin/env python3
"""Generate real-terminal PNG screenshots for ndelta documentation.

Runs the real `ndelta` binary inside a real PTY and renders its ANSI output in a
real `xterm` under `Xvfb` at a fixed column width (84 cols) and auto-trimmed
variable height, then optimizes every PNG for small file size and deterministic
output.

Idempotency:
  For each shot, a semantic fingerprint of the real ANSI output (masking only
  volatile elapsed timings and random temp-file PIDs/hex suffixes) is recorded
  in `docs/assets/terminal/shots.lock.json`. If the PNG already exists and both
  the semantic output and rendering settings match, the existing PNG is kept
  byte-for-byte identical. Any change to CLI wording, byte counts, colors, or
  layout automatically re-renders and updates the affected PNG(s).

Usage:
  python3 docs/scripts/generate_terminal_shots.py [--bin PATH] [--force] [--check]
"""

from __future__ import annotations

import argparse
import errno
import fcntl
import hashlib
import json
import os
import pty
import re
import select
import shutil
import struct
import subprocess
import sys
import tempfile
import termios
import time
from dataclasses import dataclass
from pathlib import Path

from PIL import Image

REPO_ROOT = Path(__file__).resolve().parents[2]
OUT_DIR = REPO_ROOT / "docs" / "assets" / "terminal"
LOCK_PATH = OUT_DIR / "shots.lock.json"

# Visual & geometry constants (included in the lock config hash).
RENDER_CONFIG = {
    "version": 4,
    "cols": 84,
    "rows_capture": 40,
    "font": "DejaVu Sans Mono",
    "font_size": 12,
    "internal_border": 16,
    "pad_y": 16,
    "themes": {
        "dark": {
            "bg": "#16181d",
            "fg": "#e6eaf0",
            "palette": [
                "#16181d", "#f7768e", "#9ece6a", "#e0af68",
                "#7aa2f7", "#bb9af7", "#7dcfff", "#c0caf5",
                "#565f89", "#ff7a93", "#b9f27c", "#ff9e64",
                "#7da6ff", "#bb9af7", "#0db9d7", "#ffffff",
            ],
        },
        "light": {
            "bg": "#f6f8fa",
            "fg": "#24292f",
            "palette": [
                "#24292f", "#cf222e", "#1a7f37", "#9a6700",
                "#0969da", "#8250df", "#1b7c83", "#57606a",
                "#57606a", "#a40e26", "#2da44e", "#bf8700",
                "#218bff", "#a475f9", "#3192aa", "#8c959f",
            ],
        },
    },
}

PROMPT = "\x1b[1;34m$\x1b[0m"

HANDBOOK_V1 = """# Operations Handbook

## Deploy checklist

1. Run the test suite on the release branch.
2. Tag the release as `v1.4.0`.
3. Build the release binary and upload checksums.
4. Notify `#ops` before rolling out to eu-west.
5. Watch error rates for 15 minutes after rollout.

## On-call rotation

Primary: Maya Chen (maya@example.com)
Secondary: Jonas Weber (jonas@example.com)
Escalation window: 15 minutes.
"""

HANDBOOK_V2 = """# Operations Handbook

## Deploy checklist

1. Run the test suite on the release branch.
2. Tag the release as `v1.5.0`.
3. Build the release binary, sign it, and upload checksums.
4. Notify `#ops` before rolling out to eu-west.
5. Watch error rates for 15 minutes after rollout.

## On-call rotation

Primary: Maya Chen (maya@example.com)
Secondary: Jonas Weber (jonas@example.com)
Escalation window: 10 minutes.
"""

HIST_V1 = """# Operations Handbook

Release: v1.4.0

## Runbooks

### High API latency
1. Check `p99` latency by region in Grafana.
2. Inspect database pool saturation and slow-query logs.
3. Drain the slowest availability zone if errors exceed 1%.

### Queue backlog
1. Verify worker pods are healthy and not crash-looping.
2. Scale consumers up by 2x while backlog exceeds 10,000 jobs.
3. Pause low-priority backfill tasks until lag drops below 60s.

### Rollback
1. Re-tag the previous known-good image in the deploy manifest.
2. Apply the rollback and watch error rates for 15 minutes.
"""

HIST_V2 = HIST_V1.replace("Release: v1.4.0", "Release: v1.5.0").replace(
    "for 15 minutes.", "for 10 minutes."
)

HIST_V3 = """# Operations Handbook

Release: v1.6.0

## Postmortem template

### Summary
- Incident ID, date, duration, and customer-visible impact.
- Service owner and incident commander.

### Timeline (UTC)
- Detection time, first mitigation, and full recovery.

### Root cause and follow-ups
- Primary trigger and contributing factors.
- Action items with owner and target week.
"""

HIST_V4 = (
    HIST_V3.replace("Release: v1.6.0", "Release: v1.7.0")
    + "\n"
    + HIST_V2[HIST_V2.index("## Runbooks") :]
)


@dataclass
class ShotSpec:
    name: str
    commands: list[tuple[str, str, int]]  # (displayed_cmd, shell_cmd, expected_rc)
    subdir: str


def find_ndelta_bin(explicit: str | None) -> Path:
    if explicit:
        p = Path(explicit).resolve()
        if not p.is_file():
            sys.exit(f"error: --bin not found: {p}")
        return p
    candidates = [
        REPO_ROOT / "target" / "dist" / "ndelta",
        REPO_ROOT / "target" / "release" / "ndelta",
        REPO_ROOT / "target" / "gate" / "ndelta",
        REPO_ROOT / "target" / "debug" / "ndelta",
    ]
    for c in candidates:
        if c.is_file() and os.access(c, os.X_OK):
            return c
    which = shutil.which("ndelta")
    if which:
        return Path(which)
    sys.exit("error: could not find ndelta binary; build it or pass --bin PATH")


def run_in_pty(cmd: str, cwd: Path, bin_dir: Path, cols: int, rows: int) -> tuple[int, str]:
    """Run a shell command attached to a real PTY so ndelta emits genuine TTY output."""
    master_fd, slave_fd = pty.openpty()
    winsize = struct.pack("HHHH", rows, cols, 0, 0)
    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, winsize)

    env = os.environ.copy()
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    env["TERM"] = "xterm-256color"
    env["COLUMNS"] = str(cols)
    for var in ("NO_COLOR", "CLICOLOR_FORCE", "NDELTA_COLOR", "NDELTA_LOG", "NDELTA_THREADS"):
        env.pop(var, None)

    proc = subprocess.Popen(
        ["bash", "-c", cmd],
        cwd=str(cwd),
        env=env,
        stdin=slave_fd,
        stdout=slave_fd,
        stderr=slave_fd,
        close_fds=True,
    )
    os.close(slave_fd)

    chunks: list[bytes] = []
    while True:
        r, _, _ = select.select([master_fd], [], [], 0.2)
        if r:
            try:
                data = os.read(master_fd, 65536)
                if not data:
                    break
                chunks.append(data)
            except OSError as exc:
                if exc.errno == errno.EIO:
                    break
                raise
        elif proc.poll() is not None:
            # Drain any trailing bytes.
            try:
                while True:
                    r2, _, _ = select.select([master_fd], [], [], 0.05)
                    if not r2:
                        break
                    data = os.read(master_fd, 65536)
                    if not data:
                        break
                    chunks.append(data)
            except OSError:
                pass
            break

    os.close(master_fd)
    rc = proc.wait()
    text = b"".join(chunks).decode("utf-8", errors="replace").replace("\r\n", "\n")
    return rc, text


def semantic_normalize(ansi_text: str) -> str:
    """Mask only volatile runtime timings, core counts, git commit stamps, and temp PID/hex names."""
    s = re.sub(r"\b\d+(?:\.\d+)?\s*(?:ms|µs|us|s)\b", "<TIME>", ansi_text)
    s = re.sub(r"\b\d+\.\d{3}\s*s:", "<TS>:", s)
    s = re.sub(r"\.ndelta-\d+-[0-9a-f]{16}\.tmp", ".ndelta-<PID>-<HEX>.tmp", s)
    s = re.sub(r"\(\d+\s+cores\)", "(<N> cores)", s)
    s = re.sub(r"\([0-9a-f]{7,12}\s+\d{4}-\d{2}-\d{2}\)", "(<COMMIT> <DATE>)", s)
    return s


def config_hash() -> str:
    payload = json.dumps(RENDER_CONFIG, sort_keys=True).encode("utf-8")
    return hashlib.sha256(payload).hexdigest()[:16]


def render_ansi_in_xterm(
    ansi_transcript: str,
    out_png: Path,
    theme_name: str,
    work_dir: Path,
    display: str,
) -> tuple[int, int]:
    """Render an ANSI transcript inside a real xterm under Xvfb and save optimized PNG."""
    theme = RENDER_CONFIG["themes"][theme_name]
    transcript_file = work_dir / f".transcript-{out_png.stem}.txt"
    done_flag = work_dir / f".done-{out_png.stem}"
    runner = work_dir / f".run-{out_png.stem}.sh"
    raw_png = work_dir / f".raw-{out_png.stem}.png"

    # xterm dims SGR 2 toward black, which barely softens dark text on a light
    # background; map SGR 2 to color8 (muted gray) on light theme to match modern
    # light-mode terminals (Ghostty, iTerm2, Kitty, VS Code).
    rendered_text = (
        ansi_transcript.replace("\x1b[2m", "\x1b[90m")
        if theme_name == "light"
        else ansi_transcript
    )
    transcript_file.write_text(rendered_text, encoding="utf-8")
    if done_flag.exists():
        done_flag.unlink()
    if raw_png.exists():
        raw_png.unlink()

    runner.write_text(
        f"""#!/usr/bin/env bash
cat "{transcript_file}"
printf '\\033[?25l'
touch "{done_flag}"
sleep 30
""",
        encoding="utf-8",
    )
    runner.chmod(0o755)

    cols = RENDER_CONFIG["cols"]
    rows = RENDER_CONFIG["rows_capture"]
    cmd = [
        "xterm",
        "-geometry", f"{cols}x{rows}+0+0",
        "-fa", RENDER_CONFIG["font"],
        "-fs", str(RENDER_CONFIG["font_size"]),
        "-bg", theme["bg"],
        "-fg", theme["fg"],
        "-xrm", f"XTerm*internalBorder: {RENDER_CONFIG['internal_border']}",
        "-xrm", "XTerm*cursorBlink: false",
        "-xrm", f"XTerm*cursorColor: {theme['bg']}",
        "+sb",
    ]
    for i, color in enumerate(theme["palette"]):
        cmd += ["-xrm", f"XTerm*color{i}: {color}"]
    cmd += ["-e", "bash", str(runner)]

    env = os.environ.copy()
    env["DISPLAY"] = display
    xproc = subprocess.Popen(cmd, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    try:
        for _ in range(200):
            if done_flag.exists():
                break
            time.sleep(0.03)
        time.sleep(0.18)

        tree = subprocess.check_output(["xwininfo", "-root", "-tree"], env=env, text=True)
        wid = None
        for line in tree.splitlines():
            if '"xterm"' in line or '"bash"' in line:
                m = re.search(r"0x[0-9a-fA-F]+", line)
                if m:
                    wid = m.group(0)
                    break
        if not wid:
            raise RuntimeError(f"could not locate xterm window for {out_png.name}")

        subprocess.check_call(["scrot", "-w", wid, "-o", str(raw_png)], env=env)
    finally:
        xproc.terminate()
        try:
            xproc.wait(timeout=3)
        except subprocess.TimeoutExpired:
            xproc.kill()
            xproc.wait()

    # Auto-trim height while preserving the exact consistent terminal width.
    img = Image.open(raw_png).convert("RGB")
    bg_hex = theme["bg"].lstrip("#")
    bg_rgb = tuple(int(bg_hex[i : i + 2], 16) for i in (0, 2, 4))
    w, h = img.size
    pixels = img.load()

    bottom = 0
    for y in range(h - 1, -1, -1):
        row_has_ink = False
        for x in range(w):
            if pixels[x, y] != bg_rgb:
                row_has_ink = True
                break
        if row_has_ink:
            bottom = y
            break

    pad_y = RENDER_CONFIG["pad_y"]
    crop_h = min(h, max(bottom + 1 + pad_y, pad_y * 2 + 20))
    cropped = img.crop((0, 0, w, crop_h))

    # Optimize PNG size cleanly: quantize to 256-color adaptive palette (crisp text, ~3-15 KiB).
    pal = cropped.quantize(colors=256, method=Image.Quantize.FASTOCTREE, dither=Image.Dither.NONE)
    out_png.parent.mkdir(parents=True, exist_ok=True)
    pal.save(out_png, format="PNG", optimize=True, compress_level=9)
    return cropped.size


def prepare_fixtures(work: Path) -> None:
    # 1. Quickstart / index / untrusted / limits handbook files
    qb = work / "quickstart"
    qb.mkdir(parents=True, exist_ok=True)
    (qb / "handbook-v1.md").write_text(HANDBOOK_V1, encoding="utf-8")
    (qb / "handbook-v2.md").write_text(HANDBOOK_V2, encoding="utf-8")

    # 2. Histories files
    hb = work / "histories"
    hb.mkdir(parents=True, exist_ok=True)
    (hb / "v1.md").write_text(HIST_V1, encoding="utf-8")
    (hb / "v2.md").write_text(HIST_V2, encoding="utf-8")
    (hb / "v3.md").write_text(HIST_V3, encoding="utf-8")
    (hb / "v4.md").write_text(HIST_V4, encoding="utf-8")

    # 3. Gzipped log files (choose-a-level + trim-binary-size), exact `gzip -n` output
    gb = work / "gzip"
    gb.mkdir(parents=True, exist_ok=True)
    lines = [
        f"record-{i:04d}: service=api region=eu-west retries=3 timeout_ms=250\n"
        for i in range(1, 201)
    ]
    lines_v2 = list(lines)
    lines_v2[4] = lines_v2[4].replace("timeout_ms=250", "timeout_ms=500")
    for name, content in (("log-v1.gz", "".join(lines)), ("log-v2.gz", "".join(lines_v2))):
        compressed = subprocess.check_output(["gzip", "-n"], input=content.encode("utf-8"))
        (gb / name).write_bytes(compressed)

    # 4. Batch files
    bb = work / "batch_demo"
    (bb / "batch").mkdir(parents=True, exist_ok=True)
    (bb / "batch" / "ch1-v1.md").write_text("v1 chapter 1\n", encoding="utf-8")
    (bb / "batch" / "ch1-v2.md").write_text("v2 chapter 1\n", encoding="utf-8")
    (bb / "batch" / "ch2-v1.md").write_text("v1 chapter 2\n", encoding="utf-8")
    (bb / "batch" / "ch2-v2.md").write_text("v2 chapter 2\n", encoding="utf-8")
    (bb / "batch" / "ch3-v1.md").write_text("v1 chapter 3\n", encoding="utf-8")
    (bb / "batch" / "ch3-v2.md").write_text("v2 chapter 3\n", encoding="utf-8")
    (bb / "batch" / "items.txt").write_text(
        "batch/ch1-v1.md\tbatch/ch1-v2.md\tbatch/ch1.nd\n"
        "batch/ch2-v1.md\tbatch/ch2-v2.md\tbatch/ch2.nd\n"
        "batch/ch3-v1.md\tbatch/ch3-v2.md\tbatch/ch3.nd\n",
        encoding="utf-8",
    )

    # 5. Streaming >16 MiB log files
    sb = work / "stream"
    sb.mkdir(parents=True, exist_ok=True)
    stream_lines = [
        f"2026-11-01T12:00:00Z INFO request={i:07d} status=200 latency_ms=14\n"
        for i in range(1, 280_001)
    ]
    (sb / "events-v1.log").write_text("".join(stream_lines), encoding="utf-8")
    stream_lines[139_999] = stream_lines[139_999].replace(
        "status=200 latency_ms=14", "status=503 latency_ms=912"
    )
    (sb / "events-v2.log").write_text("".join(stream_lines), encoding="utf-8")

    # 6. Rust scratch crate for real `cargo run --quiet` shots
    rb = work / "rust_demo"
    (rb / "src" / "bin").mkdir(parents=True, exist_ok=True)
    (rb / "handbook-v1.md").write_text(HANDBOOK_V1, encoding="utf-8")
    (rb / "handbook-v2.md").write_text(HANDBOOK_V2, encoding="utf-8")
    (rb / "v1.md").write_text(HIST_V1, encoding="utf-8")
    (rb / "v2.md").write_text(HIST_V2, encoding="utf-8")
    (rb / "v3.md").write_text(HIST_V3, encoding="utf-8")
    (rb / "v4.md").write_text(HIST_V4, encoding="utf-8")
    (rb / "Cargo.toml").write_text(
        f"""[package]
name = "doc-examples"
version = "0.1.0"
edition = "2024"

[dependencies]
ndelta = {{ path = "{REPO_ROOT / 'crates' / 'ndelta'}" }}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "rust_step2.rs").write_text(
        """fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let delta = ndelta::encode(&base, &new);
    let rebuilt = ndelta::decode(&base, &delta)?;
    assert_eq!(rebuilt, new);

    println!("delta: {} bytes (rebuilt {} bytes, identical)", delta.len(), rebuilt.len());
    Ok(())
}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "rust_step3.rs").write_text(
        """use ndelta::{DecodeOptions, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let enc_opts = Options::level(3).check(true);
    let checked = ndelta::encode_with(&base, &new, enc_opts);

    let info = ndelta::inspect(base.len(), &checked)?;
    let expected_len = info.output_len.expect("single-base delta has known length");
    let dec_opts = DecodeOptions::new()
        .max_output(1 << 20)
        .max_memory(Some(64 << 20));
    let rebuilt = ndelta::decode_with(&base, &checked, dec_opts)?;
    assert_eq!(rebuilt.len(), expected_len);

    println!("checked delta: {} bytes, rebuilds {} bytes", checked.len(), expected_len);
    Ok(())
}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "rust_step4.rs").write_text(
        """use ndelta::{DecodeOptions, Error, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let enc_opts = Options::level(3).check(true);
    let checked = ndelta::encode_with(&base, &new, enc_opts);

    let info = ndelta::inspect(base.len(), &checked)?;
    let expected_len = info.output_len.expect("single-base delta has known length");
    let dec_opts = DecodeOptions::new()
        .max_output(1 << 20)
        .max_memory(Some(64 << 20));
    let rebuilt = ndelta::decode_with(&base, &checked, dec_opts)?;
    assert_eq!(rebuilt.len(), expected_len);

    println!("checked delta: {} bytes, rebuilds {} bytes", checked.len(), expected_len);

    let mut wrong_base = base.clone();
    wrong_base[0] ^= b' ';
    match ndelta::decode_with(&wrong_base, &checked, dec_opts) {
        Err(Error::Mismatch) => println!("wrong base: Mismatch"),
        other => panic!("unexpected: {other:?}"),
    }

    let tiny_cap = DecodeOptions::new().max_output(200);
    match ndelta::decode_with(&base, &checked, tiny_cap) {
        Err(Error::TooLarge) => println!("tiny cap: TooLarge"),
        other => panic!("unexpected: {other:?}"),
    }
    Ok(())
}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "rust_step5.rs").write_text(
        """use ndelta::{DecodeOptions, Decoder, Error, Options};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let enc_opts = Options::level(3).check(true);
    let checked = ndelta::encode_with(&base, &new, enc_opts);

    let info = ndelta::inspect(base.len(), &checked)?;
    let expected_len = info.output_len.expect("single-base delta has known length");
    let dec_opts = DecodeOptions::new()
        .max_output(1 << 20)
        .max_memory(Some(64 << 20));
    let rebuilt = ndelta::decode_with(&base, &checked, dec_opts)?;
    assert_eq!(rebuilt.len(), expected_len);

    println!("checked delta: {} bytes, rebuilds {} bytes", checked.len(), expected_len);

    let mut wrong_base = base.clone();
    wrong_base[0] ^= b' ';
    match ndelta::decode_with(&wrong_base, &checked, dec_opts) {
        Err(Error::Mismatch) => println!("wrong base: Mismatch"),
        other => panic!("unexpected: {other:?}"),
    }

    let tiny_cap = DecodeOptions::new().max_output(200);
    match ndelta::decode_with(&base, &checked, tiny_cap) {
        Err(Error::TooLarge) => println!("tiny cap: TooLarge"),
        other => panic!("unexpected: {other:?}"),
    }

    let delta = ndelta::encode(&base, &new);
    let mut decoder = Decoder::new();
    let mut out = Vec::new();
    let pairs = [(&base[..], &delta[..]), (&base[..], &checked[..])];

    for (b, d) in pairs {
        decoder.decode_into(b, d, dec_opts, &mut out)?;
        assert_eq!(out, new);
    }
    println!("decoded {} deltas with one Decoder", pairs.len());
    Ok(())
}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "histories_rust.rs").write_text(
        """use ndelta::{Chain, DecodeOptions, Options, Version};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let v1 = std::fs::read("v1.md")?;
    let v2 = std::fs::read("v2.md")?;
    let v3 = std::fs::read("v3.md")?;
    let v4 = std::fs::read("v4.md")?;

    let mut writer = Chain::new(Options::level(3));
    let mut deltas = Vec::new();
    for (i, ver) in [&v1, &v2, &v3, &v4].iter().enumerate() {
        let d = writer.push(ver);
        println!("v{} delta: {} bytes", i + 1, d.len());
        deltas.push(d);
    }

    let mut reader = Chain::new(Options::default());
    let mut rebuilt = Vec::new();
    for d in &deltas {
        rebuilt.push(reader.read(d, DecodeOptions::new())?);
    }
    assert_eq!(rebuilt, vec![v1.clone(), v2.clone(), v3.clone(), v4.clone()]);
    println!("rebuilt {} versions identically", rebuilt.len());

    let history = [Version::Data(&v1), Version::Delta(&deltas[1]), Version::Delta(&deltas[2])];
    let mut resumed = Chain::after(&history, Options::level(3), DecodeOptions::new())?;
    let v4_again = resumed.push(&v4);
    assert_eq!(v4_again, deltas[3]);
    assert_eq!(ndelta::decode(&history, &deltas[3])?, v4);
    println!("resumed Chain::after wrote identical {}-byte v4 delta", v4_again.len());
    Ok(())
}
""",
        encoding="utf-8",
    )
    (rb / "src" / "bin" / "limits_rust.rs").write_text(
        """use ndelta::{LimitError, Limits, Options};

const CI_LIMITS: Limits = Limits::new()
    .suffix_array_max(64 << 20)
    .index_bits(22);

fn parse_runtime_limits(pairs: &[(&str, Option<u64>)]) -> Result<Limits, LimitError> {
    let mut limits = Limits::new();
    for &(name, value) in pairs {
        limits = limits.set(name, value)?;
    }
    Ok(limits)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let base = std::fs::read("handbook-v1.md")?;
    let new = std::fs::read("handbook-v2.md")?;

    let delta = ndelta::encode_with(&base, &new, Options::level(5).limits(CI_LIMITS));
    assert_eq!(ndelta::decode(&base, &delta)?, new);
    println!("const limits delta: {} bytes", delta.len());

    let rt = parse_runtime_limits(&[
        ("suffix-array-max", Some(64 << 20)),
        ("index-bits", Some(22)),
    ])?;
    let delta2 = ndelta::encode_with(&base, &new, Options::level(5).limits(rt));
    assert_eq!(delta, delta2);
    println!("runtime limits delta: {} bytes (identical)", delta2.len());
    Ok(())
}
""",
        encoding="utf-8",
    )


def build_specs() -> list[ShotSpec]:
    return [
        # Landing page (index.md): uses fresh copies so quickstart doesn't collide
        ShotSpec(
            "index-cli.png",
            [
                (
                    "ndelta encode handbook-v1.md handbook-v2.md -o v2.nd",
                    "ndelta encode handbook-v1.md handbook-v2.md -o v2.nd",
                    0,
                ),
                (
                    "ndelta decode handbook-v1.md v2.nd -o rebuilt.md",
                    "ndelta decode handbook-v1.md v2.nd -o rebuilt.md",
                    0,
                ),
            ],
            "quickstart",
        ),
        # Install (install.md)
        ShotSpec(
            "install-version.png",
            [
                ("ndelta --version", "ndelta --version", 0),
            ],
            "quickstart",
        ),
        # Quickstart (quickstart.md)
        ShotSpec(
            "quickstart-wc.png",
            [
                (
                    "wc -c handbook-v1.md handbook-v2.md",
                    "wc -c handbook-v1.md handbook-v2.md",
                    0,
                ),
            ],
            "quickstart",
        ),
        ShotSpec(
            "quickstart-encode.png",
            [
                (
                    "ndelta encode handbook-v1.md handbook-v2.md -o v2.nd",
                    "rm -f v2.nd && ndelta encode handbook-v1.md handbook-v2.md -o v2.nd",
                    0,
                ),
            ],
            "quickstart",
        ),
        ShotSpec(
            "quickstart-info.png",
            [
                (
                    "ndelta info handbook-v1.md v2.nd",
                    "ndelta info handbook-v1.md v2.nd",
                    0,
                ),
            ],
            "quickstart",
        ),
        ShotSpec(
            "quickstart-decode.png",
            [
                (
                    "ndelta decode handbook-v1.md v2.nd -o rebuilt.md",
                    "rm -f rebuilt.md && ndelta decode handbook-v1.md v2.nd -o rebuilt.md",
                    0,
                ),
                (
                    'cmp handbook-v2.md rebuilt.md && echo "identical"',
                    'cmp handbook-v2.md rebuilt.md && echo "identical"',
                    0,
                ),
            ],
            "quickstart",
        ),
        # Histories (tutorial/histories.md)
        ShotSpec(
            "histories-encode.png",
            [
                ("ndelta encode v1.md v2.md -o v2.nd", "ndelta encode v1.md v2.md -o v2.nd", 0),
                (
                    "ndelta encode v1.md -d v2.nd v3.md -o v3.nd",
                    "ndelta encode v1.md -d v2.nd v3.md -o v3.nd",
                    0,
                ),
                (
                    "ndelta encode v1.md -d v2.nd -d v3.nd v4.md -o v4-history.nd",
                    "ndelta encode v1.md -d v2.nd -d v3.nd v4.md -o v4-history.nd",
                    0,
                ),
            ],
            "histories",
        ),
        ShotSpec(
            "histories-single.png",
            [
                (
                    "ndelta encode v3.md v4.md -o v4-single.nd",
                    "ndelta encode v3.md v4.md -o v4-single.nd",
                    0,
                ),
            ],
            "histories",
        ),
        ShotSpec(
            "histories-info.png",
            [
                (
                    "ndelta info v4-history.nd",
                    "ndelta info v4-history.nd",
                    0,
                ),
            ],
            "histories",
        ),
        ShotSpec(
            "histories-revert.png",
            [
                (
                    "ndelta encode v1.md -d v2.nd -d v3.nd -d v4-history.nd v1.md -o v5-revert.nd",
                    "ndelta encode v1.md -d v2.nd -d v3.nd -d v4-history.nd v1.md -o v5-revert.nd",
                    0,
                ),
            ],
            "histories",
        ),
        ShotSpec(
            "histories-decode.png",
            [
                (
                    "ndelta decode v1.md -d v2.nd -d v3.nd v4-history.nd -o v4-rebuilt.md",
                    "ndelta decode v1.md -d v2.nd -d v3.nd v4-history.nd -o v4-rebuilt.md",
                    0,
                ),
                (
                    'cmp v4.md v4-rebuilt.md && echo "identical"',
                    'cmp v4.md v4-rebuilt.md && echo "identical"',
                    0,
                ),
            ],
            "histories",
        ),
        ShotSpec(
            "histories-missing-err.png",
            [
                (
                    "ndelta decode v3.md v4-history.nd -o v4-fail.md",
                    "ndelta decode v3.md v4-history.nd -o v4-fail.md",
                    1,
                ),
            ],
            "histories",
        ),
        # Choose a level (how-to/choose-a-level.md)
        ShotSpec(
            "levels-compare.png",
            [
                ("ndelta encode -1 log-v1.gz log-v2.gz -o v2-l1.nd", "ndelta encode -1 log-v1.gz log-v2.gz -o v2-l1.nd", 0),
                ("ndelta encode -2 log-v1.gz log-v2.gz -o v2-l2.nd", "ndelta encode -2 log-v1.gz log-v2.gz -o v2-l2.nd", 0),
                ("ndelta encode -3 log-v1.gz log-v2.gz -o v2-l3.nd", "ndelta encode -3 log-v1.gz log-v2.gz -o v2-l3.nd", 0),
                ("ndelta encode -5 log-v1.gz log-v2.gz -o v2-l5.nd", "ndelta encode -5 log-v1.gz log-v2.gz -o v2-l5.nd", 0),
                ("ndelta encode -6 log-v1.gz log-v2.gz -o v2-l6.nd", "ndelta encode -6 log-v1.gz log-v2.gz -o v2-l6.nd", 0),
            ],
            "gzip",
        ),
        # Untrusted deltas (how-to/untrusted-deltas.md)
        ShotSpec(
            "untrusted-max-output.png",
            [
                (
                    "ndelta decode --max-output 200 --max-memory 4M \\\n"
                    "  handbook-v1.md v2.nd -o rebuilt-small.md",
                    "ndelta decode --max-output 200 --max-memory 4M handbook-v1.md v2.nd -o rebuilt-small.md",
                    1,
                ),
            ],
            "quickstart",
        ),
        ShotSpec(
            "untrusted-check.png",
            [
                (
                    "ndelta encode --check handbook-v1.md handbook-v2.md -o v2-checked.nd",
                    "ndelta encode --check handbook-v1.md handbook-v2.md -o v2-checked.nd",
                    0,
                ),
                (
                    "printf '\\x00' | dd of=v2-checked.nd bs=1 seek=20 count=1 conv=notrunc 2>/dev/null",
                    "printf '\\x00' | dd of=v2-checked.nd bs=1 seek=20 count=1 conv=notrunc 2>/dev/null",
                    0,
                ),
                (
                    "ndelta decode handbook-v1.md v2-checked.nd -o bad.md",
                    "ndelta decode handbook-v1.md v2-checked.nd -o bad.md",
                    1,
                ),
            ],
            "quickstart",
        ),
        # Batch encode/decode (how-to/batch-decode.md)
        ShotSpec(
            "batch-encode.png",
            [
                ("ndelta encode --list batch/items.txt", "ndelta encode --list batch/items.txt", 0),
            ],
            "batch_demo",
        ),
        ShotSpec(
            "batch-decode.png",
            [
                (
                    "ndelta decode -f --list batch/items.txt",
                    "ndelta decode -f --list batch/items.txt",
                    0,
                ),
            ],
            "batch_demo",
        ),
        # Stream large files (how-to/stream-large-files.md)
        ShotSpec(
            "stream-encode.png",
            [
                (
                    "ndelta encode --stream events-v1.log events-v2.log -o events-stream.nd",
                    "ndelta encode --stream events-v1.log events-v2.log -o events-stream.nd",
                    0,
                ),
            ],
            "stream",
        ),
        ShotSpec(
            "stream-decode.png",
            [
                (
                    "ndelta decode events-v1.log events-stream.nd -o events-rebuilt.log",
                    "ndelta decode events-v1.log events-stream.nd -o events-rebuilt.log",
                    0,
                ),
                (
                    'cmp events-v2.log events-rebuilt.log && echo "identical"',
                    'cmp events-v2.log events-rebuilt.log && echo "identical"',
                    0,
                ),
            ],
            "stream",
        ),
        # Trim binary size (how-to/trim-binary-size.md)
        ShotSpec(
            "trim-nocont.png",
            [
                (
                    "ndelta encode --no-containers --no-zstd --no-jvm --no-fonts \\\n"
                    "  --no-base64 --no-words --no-cm log-v1.gz log-v2.gz -o log-nocont.nd",
                    "ndelta encode --no-containers --no-zstd --no-jvm --no-fonts --no-base64 --no-words --no-cm log-v1.gz log-v2.gz -o log-nocont.nd",
                    0,
                ),
            ],
            "gzip",
        ),
        ShotSpec(
            "trim-info-with.png",
            [
                (
                    "ndelta encode log-v1.gz log-v2.gz -o log-l3.nd",
                    "ndelta encode log-v1.gz log-v2.gz -o log-l3.nd",
                    0,
                ),
                (
                    "ndelta info log-v1.gz log-l3.nd",
                    "ndelta info log-v1.gz log-l3.nd",
                    0,
                ),
            ],
            "gzip",
        ),
        ShotSpec(
            "trim-info-without.png",
            [
                (
                    "ndelta info log-v1.gz log-nocont.nd",
                    "ndelta info log-v1.gz log-nocont.nd",
                    0,
                ),
            ],
            "gzip",
        ),
        # Limits worked example (reference/limits.md)
        ShotSpec(
            "limits-encode.png",
            [
                (
                    "ndelta encode -5 -vv --limit suffix-array-max=64M --limit index-bits=22 \\\n"
                    "  handbook-v1.md handbook-v2.md -o v2-ci.nd",
                    "ndelta encode -5 -vv --limit suffix-array-max=64M --limit index-bits=22 handbook-v1.md handbook-v2.md -o v2-ci.nd",
                    0,
                ),
            ],
            "quickstart",
        ),
        ShotSpec(
            "limits-decode.png",
            [
                (
                    "ndelta decode handbook-v1.md v2-ci.nd -o rebuilt-ci.md",
                    "ndelta decode handbook-v1.md v2-ci.nd -o rebuilt-ci.md",
                    0,
                ),
            ],
            "quickstart",
        ),
        # Rust tutorial & library `cargo run --quiet` outputs
        ShotSpec(
            "rust-step2.png",
            [("cargo run --quiet", "cargo run --quiet --bin rust_step2", 0)],
            "rust_demo",
        ),
        ShotSpec(
            "rust-step3.png",
            [("cargo run --quiet", "cargo run --quiet --bin rust_step3", 0)],
            "rust_demo",
        ),
        ShotSpec(
            "rust-step4.png",
            [("cargo run --quiet", "cargo run --quiet --bin rust_step4", 0)],
            "rust_demo",
        ),
        ShotSpec(
            "rust-step5.png",
            [("cargo run --quiet", "cargo run --quiet --bin rust_step5", 0)],
            "rust_demo",
        ),
        ShotSpec(
            "histories-rust.png",
            [("cargo run --quiet", "cargo run --quiet --bin histories_rust", 0)],
            "rust_demo",
        ),
        ShotSpec(
            "limits-rust.png",
            [("cargo run --quiet", "cargo run --quiet --bin limits_rust", 0)],
            "rust_demo",
        ),
    ]


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", dest="bin_path", help="Path to ndelta binary")
    parser.add_argument("--force", action="store_true", help="Re-render all PNGs even if unchanged")
    parser.add_argument("--check", action="store_true", help="Fail if any PNG is missing or stale")
    args = parser.parse_args()

    ndelta_bin = find_ndelta_bin(args.bin_path)
    bin_dir = ndelta_bin.parent
    cols = RENDER_CONFIG["cols"]
    rows = RENDER_CONFIG["rows_capture"]
    cfg_hash = config_hash()

    prev_lock: dict = {}
    if LOCK_PATH.is_file():
        prev_lock = json.loads(LOCK_PATH.read_text(encoding="utf-8"))
    prev_shots: dict[str, str] = prev_lock.get("shots", {})
    prev_cfg = prev_lock.get("config_hash")

    with tempfile.TemporaryDirectory(prefix="ndelta-doc-shots-") as tmp:
        work = Path(tmp)
        prepare_fixtures(work)

        specs = build_specs()
        transcripts: dict[str, tuple[str, str]] = {}

        for spec in specs:
            cwd = work / spec.subdir
            parts: list[str] = []
            for display_cmd, shell_cmd, expected_rc in spec.commands:
                rc, out = run_in_pty(shell_cmd, cwd, bin_dir, cols, rows)
                if rc != expected_rc:
                    sys.exit(
                        f"error: shot {spec.name} command failed (rc={rc}, expected {expected_rc}):\n"
                        f"  cmd: {shell_cmd}\n  out:\n{out}"
                    )
                out_clean = out.rstrip("\n")
                parts.append(f"{PROMPT} {display_cmd}\n{out_clean}\n" if out_clean else f"{PROMPT} {display_cmd}\n")
            # Separate consecutive commands with one blank row so multi-command shots stay readable.
            transcript = "\n".join(parts)
            sem_hash = hashlib.sha256(semantic_normalize(transcript).encode("utf-8")).hexdigest()[:16]
            transcripts[spec.name] = (transcript, sem_hash)

        to_render: list[tuple[str, str]] = []  # (spec_name, theme)
        for spec in specs:
            stem = Path(spec.name).stem
            _, sem_hash = transcripts[spec.name]
            for theme_name in ("light", "dark"):
                out_png = OUT_DIR / f"{stem}-{theme_name}.png"
                unchanged = (
                    not args.force
                    and out_png.is_file()
                    and prev_cfg == cfg_hash
                    and prev_shots.get(spec.name) == sem_hash
                )
                if not unchanged:
                    to_render.append((spec.name, theme_name))

        if args.check:
            if to_render:
                names = [f"{Path(n).stem}-{t}.png" for n, t in to_render]
                print("Stale or missing terminal screenshots:", ", ".join(names), file=sys.stderr)
                return 1
            print(f"All {len(specs) * 2} terminal screenshots ({len(specs)} light/dark pairs) are up to date.")
            return 0

        if to_render:
            display = ":98"
            xvfb = subprocess.Popen(
                ["Xvfb", display, "-screen", "0", "1600x2000x24"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            try:
                time.sleep(0.4)
                for name, theme_name in to_render:
                    transcript, _ = transcripts[name]
                    stem = Path(name).stem
                    out_png = OUT_DIR / f"{stem}-{theme_name}.png"
                    w, h = render_ansi_in_xterm(transcript, out_png, theme_name, work, display)
                    kb = out_png.stat().st_size / 1024.0
                    print(f"rendered {out_png.name:34s} {w}x{h:<4d}  {kb:5.1f} KiB")
            finally:
                xvfb.terminate()
                try:
                    xvfb.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    xvfb.kill()
                    xvfb.wait()
        else:
            print(f"All {len(specs) * 2} terminal screenshots unchanged (byte-identical).")

        new_lock = {
            "config_hash": cfg_hash,
            "shots": {spec.name: transcripts[spec.name][1] for spec in specs},
        }
        OUT_DIR.mkdir(parents=True, exist_ok=True)
        lock_text = json.dumps(new_lock, indent=2, sort_keys=True) + "\n"
        if not LOCK_PATH.is_file() or LOCK_PATH.read_text(encoding="utf-8") != lock_text:
            LOCK_PATH.write_text(lock_text, encoding="utf-8")

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
