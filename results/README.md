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
version.
