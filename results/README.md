# Machine-named results

This directory stores measurement records named after the host and crate
version:

```text
results/<cpu>-<os>-v<version>.md
```

`scripts/write_machine_results.py` detects the current machine and writes the
matching Markdown file. Historical campaigns are kept beside the current run
under the same naming scheme.

These files record that the listed results were given for that machine and
version. The current Linux record compares yimalloc with mimalloc, jemalloc,
and glibc:
[`intel-xeon-ubuntu-24.04-linux-v0.3.1.md`](intel-xeon-ubuntu-24.04-linux-v0.3.1.md).
The protocol is documented in [`docs/benchmarks.md`](../docs/benchmarks.md).
