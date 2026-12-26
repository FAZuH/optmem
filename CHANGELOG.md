## [0.1.1](https://github.com/FAZuH/optmem/compare/v0.1.0...v0.1.1) (2026-12-26)

## 0.1.0 (2026-12-26)


### ⚠ BREAKING CHANGES

* **storage:** existing file stores are refused until 'memo migrate' imports them. Python OptMem compatibility is dropped.

### Features

* add generated memory instruction snapshots ([5d68c43](https://github.com/FAZuH/optmem/commit/5d68c43ad3d8bde2ad34a6a9bba83cd752afacda))
* edit a note in place and report covering summaries ([01bc4fa](https://github.com/FAZuH/optmem/commit/01bc4fa6353bed2a2a03b44cb7efcf13d4c8b4b1))
* **mcp:** serve named stores over HTTP with token roles and plain routes ([983dcea](https://github.com/FAZuH/optmem/commit/983dcea754e0255defb2f5b481b7f65df699a8b3))
* **mcp:** serve over Streamable HTTP with bearer auth ([ce2ab7d](https://github.com/FAZuH/optmem/commit/ce2ab7dc71f82e911620f57f89619c2ff5f4107c))
* **storage:** store memory in SQLite ([a7c12c9](https://github.com/FAZuH/optmem/commit/a7c12c90a6dcd407e36722f01d5395b4ad81dfec))
* view without summaries, due jobs and versioned summary submit ([8ea97d9](https://github.com/FAZuH/optmem/commit/8ea97d9cdb8929f56f01ebbddc9e249ae0e73196))


### Bug Fixes

* count sparse summaries and forget only what exists ([0c5167b](https://github.com/FAZuH/optmem/commit/0c5167bb6e23a293df6b95501318111c9ae8eed5))
* **mcp:** bound shutdown and serve MCP only on /mcp ([eb1d10a](https://github.com/FAZuH/optmem/commit/eb1d10a059478047a30d8eb5d1d713972ea44e4a))
* **mcp:** close plain-route auth gap and honour per-store config ([b9de5dc](https://github.com/FAZuH/optmem/commit/b9de5dc0875ad1897030f2a7371e64b5751168cd))
