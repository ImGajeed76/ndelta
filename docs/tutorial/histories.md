---
title: Delta-compress a version history
description: Encode and decode multi-version file histories with ndelta so reverts and merges reuse earlier versions automatically, on the CLI and with Rust Chain.
authors:
  - handle: imgajeed
  - name: Gemini
    url: https://gemini.google.com
docolin:
  schema_version: 1
  kind: tools/ndelta/tutorial/histories
  type: tutorial
  applies_to:
    - ndelta >= 0.1
    - rust >= 1.92
  language: en
  difficulty: intermediate
  time_estimate: 10m
  status: published
  aliases:
    - version histories
    - history delta
    - ndelta chain
    - multi-version delta
  prev: ./rust-library.md
  next: ../how-to/choose-a-level.md
---

# Delta-compress a version history

Pass earlier versions (files or deltas) to `ndelta`; the encoder considers the versions given, and deltas may name any earlier version for reverts, restores, and merges. In the walkthrough below, restoring deleted sections from an older revision shrinks the patch from **248 B** (against `v3.md` alone) to **12 B**:

```mermaid
flowchart LR
    v1["v1.md\nRunbooks"] --> v2["v2.md\nRunbooks (edited)"]
    v2 --> v3["v3.md\nPostmortem template"]
    v3 -. "copies template" .-> v4["v4.md\nTemplate + Runbooks\n(12 B delta)"]
    v2 -. "copies runbooks" .-> v4
```

## 1. Create a four-version history

Start with four versions of an operations handbook (`v1.md` to `v4.md`). `v2.md` edits two lines, `v3.md` replaces the runbooks with a postmortem template, and `v4.md` restores the runbooks below the template:

=== "v1 → v2"
    !!! diff "v1.md → v2.md"
        ```markdown
        # Operations Handbook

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
        ```

        ```markdown
        # Operations Handbook

        Release: v1.5.0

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
        2. Apply the rollback and watch error rates for 10 minutes.
        ```

=== "v2 → v3"
    !!! diff "v2.md → v3.md"
        ```markdown
        # Operations Handbook

        Release: v1.5.0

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
        2. Apply the rollback and watch error rates for 10 minutes.
        ```

        ```markdown
        # Operations Handbook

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
        ```

=== "v3 → v4"
    !!! diff "v3.md → v4.md"
        ```markdown
        # Operations Handbook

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
        ```

        ```markdown
        # Operations Handbook

        Release: v1.7.0

        ## Postmortem template

        ### Summary
        - Incident ID, date, duration, and customer-visible impact.
        - Service owner and incident commander.

        ### Timeline (UTC)
        - Detection time, first mitigation, and full recovery.

        ### Root cause and follow-ups
        - Primary trigger and contributing factors.
        - Action items with owner and target week.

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
        2. Apply the rollback and watch error rates for 10 minutes.
        ```

??? note "Create v1.md to v4.md"
    ```bash
    mkdir history-demo && cd history-demo

    cat <<'EOF' > v1.md
    # Operations Handbook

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
    EOF

    cat <<'EOF' > v2.md
    # Operations Handbook

    Release: v1.5.0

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
    2. Apply the rollback and watch error rates for 10 minutes.
    EOF

    cat <<'EOF' > v3.md
    # Operations Handbook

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
    EOF

    cat <<'EOF' > v4.md
    # Operations Handbook

    Release: v1.7.0

    ## Postmortem template

    ### Summary
    - Incident ID, date, duration, and customer-visible impact.
    - Service owner and incident commander.

    ### Timeline (UTC)
    - Detection time, first mitigation, and full recovery.

    ### Root cause and follow-ups
    - Primary trigger and contributing factors.
    - Action items with owner and target week.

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
    2. Apply the rollback and watch error rates for 10 minutes.
    EOF
    ```

## 2. Encode each version against its history (CLI)

Pass earlier versions oldest first, prefixing stored deltas with `-d`:

```bash
ndelta encode v1.md v2.md -o v2.nd
ndelta encode v1.md -d v2.nd v3.md -o v3.nd
ndelta encode v1.md -d v2.nd -d v3.nd v4.md -o v4-history.nd
```

!!! output
    ![Terminal output encoding v2.nd (8 B), v3.nd (135 B), and v4-history.nd (12 B, 1.3% of 907 B)](../assets/terminal/histories-encode-light.png){ .light-only }
    ![Terminal output encoding v2.nd (8 B), v3.nd (135 B), and v4-history.nd (12 B, 1.3% of 907 B)](../assets/terminal/histories-encode-dark.png){ .dark-only }

Compare against encoding from `v3.md` alone:

```bash
ndelta encode v3.md v4.md -o v4-single.nd
```

!!! output
    ![Terminal output: wrote v4-single.nd: 248 B (27.3% of 907 B)](../assets/terminal/histories-single-light.png){ .light-only }
    ![Terminal output: wrote v4-single.nd: 248 B (27.3% of 907 B)](../assets/terminal/histories-single-dark.png){ .dark-only }

`ndelta` reuses `v3.md` for the template and `v2.md` for the runbooks. You can inspect `v4-history.nd` by itself to see how many earlier versions a decoder needs to fetch. Pass `--decode` with the real history when you also want the exact rebuilt size or an integrity check:

```bash
ndelta info v4-history.nd
```

!!! output
    ![Terminal output of ndelta info v4-history.nd showing delta 12 B, format history, fast copies and literals, requires 2 earlier versions](../assets/terminal/histories-info-light.png){ .light-only }
    ![Terminal output of ndelta info v4-history.nd showing delta 12 B, format history, fast copies and literals, requires 2 earlier versions](../assets/terminal/histories-info-dark.png){ .dark-only }

An exact revert to `v1.md` encodes in 1 byte:

```bash
ndelta encode v1.md -d v2.nd -d v3.nd -d v4-history.nd v1.md -o v5-revert.nd
```

!!! output
    ![Terminal output: wrote v5-revert.nd: 1 B (0.17% of 577 B)](../assets/terminal/histories-revert-light.png){ .light-only }
    ![Terminal output: wrote v5-revert.nd: 1 B (0.17% of 577 B)](../assets/terminal/histories-revert-dark.png){ .dark-only }

## 3. Decode a history delta (CLI)

Decode oldest first back to a full snapshot (`v1.md` so `v2.nd` can rebuild), or pass `v2.md v3.md` directly since `v4-history.nd` only needs 2 versions:

```bash
ndelta decode v1.md -d v2.nd -d v3.nd v4-history.nd -o v4-rebuilt.md
cmp v4.md v4-rebuilt.md && echo "identical"
```

!!! output
    ![Terminal output: wrote v4-rebuilt.md: 907 B from 12 B delta, followed by identical from cmp](../assets/terminal/histories-decode-light.png){ .light-only }
    ![Terminal output: wrote v4-rebuilt.md: 907 B from 12 B delta, followed by identical from cmp](../assets/terminal/histories-decode-dark.png){ .dark-only }

Passing too few versions reports the required count:

```bash
ndelta decode v3.md v4-history.nd -o v4-fail.md
```

!!! output "Expected error" { type=warning }
    ![Terminal error output: 'v4-history.nd' requires 2 earlier versions (oldest first)](../assets/terminal/histories-missing-err-light.png){ .light-only }
    ![Terminal error output: 'v4-history.nd' requires 2 earlier versions (oldest first)](../assets/terminal/histories-missing-err-dark.png){ .dark-only }

## 4. Stream a history in Rust with `Chain`

For sequential encoding or decoding without rebuilding earlier deltas on every call, use `ndelta::Chain` to keep earlier versions in memory according to `Options` (up to 1 GiB beyond the latest by default).

Create a small Rust project inside `history-demo` and copy `v1.md` through `v4.md` into it:

```bash
cargo new history-rust && cd history-rust
cargo add --git https://github.com/ImGajeed76/ndelta ndelta
cp ../v1.md ../v2.md ../v3.md ../v4.md .
```

Replace `src/main.rs` with:

```rust title="src/main.rs"
use ndelta::{Chain, DecodeOptions, Options, Version};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let v1 = std::fs::read("v1.md")?;
    let v2 = std::fs::read("v2.md")?;
    let v3 = std::fs::read("v3.md")?;
    let v4 = std::fs::read("v4.md")?;

    let mut writer = Chain::new(Options::level(3)); // (1)!
    let mut deltas = Vec::new();
    for (i, ver) in [&v1, &v2, &v3, &v4].iter().enumerate() {
        let d = writer.push(ver);
        println!("v{} delta: {} bytes", i + 1, d.len());
        deltas.push(d);
    }

    let mut reader = Chain::new(Options::default()); // (2)!
    let mut rebuilt = Vec::new();
    for d in &deltas {
        rebuilt.push(reader.read(d, DecodeOptions::new())?);
    }
    assert_eq!(rebuilt, vec![v1.clone(), v2.clone(), v3.clone(), v4.clone()]);
    println!("rebuilt {} versions identically", rebuilt.len());

    let history = [
        Version::Data(&v1),
        Version::Delta(&deltas[1]),
        Version::Delta(&deltas[2]),
    ];
    let dec = DecodeOptions::new();
    let mut resumed = Chain::after(&history, Options::level(3), dec)?; // (3)!
    let v4_again = resumed.push(&v4);
    assert_eq!(v4_again, deltas[3]);
    assert_eq!(ndelta::decode(&history, &deltas[3])?, v4); // (4)!
    println!(
        "resumed Chain::after wrote identical {}-byte v4 delta",
        v4_again.len()
    );
    Ok(())
}
```

1. Retains earlier versions in memory as you `push` so subsequent deltas never re-decode the chain.
2. Decoding ignores encode levels; `Options` here only sizes how many earlier versions the reader retains.
3. Rebuilds only the retained versions once to resume encoding from a stored snapshot + deltas (`Version::Delta(&deltas[0])` also works).
4. One-shot random-access decode against a stored slice without constructing a `Chain`.

Run `cargo run --quiet`:

!!! output
    ![Terminal output of cargo run --quiet showing v1 to v4 delta sizes (269, 8, 135, 12 bytes), 4 versions rebuilt identically, and Chain::after matching 12-byte v4 delta](../assets/terminal/histories-rust-light.png){ .light-only }
    ![Terminal output of cargo run --quiet showing v1 to v4 delta sizes (269, 8, 135, 12 bytes), 4 versions rebuilt identically, and Chain::after matching 12-byte v4 delta](../assets/terminal/histories-rust-dark.png){ .dark-only }

In a long-lived history, save periodic full snapshots (`Version::Data`) and pass only the slice from the nearest snapshot; `Chain::after` rebuilds the retained versions once.

See [Histories and Chain](../reference/rust/histories.md), [History bounds](../reference/rust/options.md#history-bounds), and [Error](../reference/rust/errors-and-info.md#error) for full API details.
