# Argument validation

## 1. Scope / trigger

`/run` policy, update routing, installed parser metadata, runtime activation and
rollback. Applies to both CLI and resident backends.

## 2. Signatures

- Python `argument_schema()` exports schema version 1 from installed
  `yt_dlp.options.create_parser()` effective option tables.
- `ArgumentSchema::from_json(Value) -> Result<ArgumentSchema, String>` validates
  option names, identity/arity metadata and schema version at runtime preparation.
- `ArgumentSchema::analyze(args, denied) -> Result<Analysis, ArgumentError>`
  identifies options without executing callbacks or allocating a process.
- `RuntimePaths.argument_schema` travels with the selected runtime identity;
  direct library callers must supply it using `AppState::with_argument_schema`.

## 3. Contracts

Reuse the existing boot probe; do not spawn Python per request or maintain a
production copy of the yt-dlp grammar. The manifest's environment and runtime
identity include the schema. Initial state, activation and rollback all take
the schema from their own `RuntimePaths`.

Acquire the updater's runtime read lease before scanning. Ordinary supervisors
retain that same lease through cleanup. Release the read lease before an update
coordinator takes its write lease. Validation precedes the execution permit,
request directory and download process.

Exact long names take priority over prefixes. yt-dlp permits several matching
spellings when they identify the same option; distinct identities are ambiguous.
Short clusters stop scanning letters when an option consumes the suffix as its
first value. Consume all remaining values, including strings equal to `--` or
looking like other options. Only an unconsumed `--` ends scanning. A deny entry
identifies the option and its aliases. The empty deny list still requires a
known grammar. Dynamic aliases, presets and config loading cannot be admitted
by this static scanner; callers must expand them explicitly.

## 4. Validation and error matrix

| Condition | Response | Resources |
| --- | --- | --- |
| Denied option or its recognized alias | 422 `ARG_REJECTED` | No execution allocation |
| Unknown/ambiguous option, missing value, illegal attached value | 422 `ARG_PARSE` | No execution allocation |
| Dynamic argument expansion without a deny match | 422 `ARG_PARSE` | No execution allocation |
| Missing runtime schema | 503 `ARGUMENT_SCHEMA_UNAVAILABLE` | No execution allocation |
| Standalone `--update` / `-U` | Service update coordinator | Release read lease first |
| Update cluster, ambiguous update abbreviation or combined update | 422 `UPDATE_ARGUMENTS` | No download dispatch |

## 5. Good / base / bad cases

- `-oURL.%(ext)s`, `-uUser --password dummy`, full `--netrc`: allowed by default.
- `--netrc-cmd x`, `--ppa x` and configured aliases: denied.
- `-o -- --exec x`: `--` is the output value; reject the later command option.
- `-- --exec x`: both tokens after the separator are positional.
- `--replace-in-metadata title -- -U --netrc`: `-U` is a replacement value.

## 6. Tests required

Use `tests/run_contract.rs` for HTTP errors and allocation ordering, and
`arguments.rs` for identities, clusters, multiple values and property cases.
`scripts/parser-contract.py` compares thousands of samples with the real
installed parser, replacing only option actions so no commands, passwords,
config reads or downloads run. Fake installer tests must verify schema equality
against the published manifest; online state tests must cover rollback as well
as activation. Docker boot smoke exercises safe arguments on both backends.

## 7. Wrong versus correct

Wrong: stop at the first literal `--`, reject every token containing `U`, exempt
individual long names from a deny-prefix heuristic, or validate against the root
state before selecting the actual execution runtime.

Correct: scan the selected parser's option identities and arities while retaining
the corresponding runtime lease; reject structures that cannot be established.
