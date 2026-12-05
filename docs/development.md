# Development

```sh
mise install    # pinned Rust and lefthook
make check      # fmt, clippy, tests (the app mod's and its installer's run on Node 20 or newer: `node --test herdr-app/tests/`)
make bench      # release performance table + target/bench/latest.json (under 2 min after build)
```

Optional pre-push checks use the same gate:

```sh
lefthook install
RUN_PRE_PUSH_CHECKS=1 git push
```

Default pushes skip verification. Verification runs locally; this repository has no GitHub Actions workflows.
Integration tests run the binary against a fake Herdr socket.
