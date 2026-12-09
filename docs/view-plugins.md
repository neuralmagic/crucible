# Pack views

A pack can ship its own view of its results. The view is a plugin in the pack's `ui/` folder.
The desktop app gives it the files the run's tasks captured, and draws the view it returns in
the Report pane: tables, charts, a Sankey flow, Markdown, a canvas. A plugin can also draw a
view of every launch of its playbook on the runs page's Report tab.

The plugin builds a view as data and the app draws it. A plugin has no imports, no network,
no files and no clock. It reads only the captured files it asks for.

```
  task ── emits_files ──> verdicts.json ─┐
  task ── emits_files ──> verdicts.json ─┤
                                         v
               plugin: inputs() ──> ["verdicts.json"]
                       view(files, params, state, event) ──> View (JSON)
                                         │
                                         v
                     the app checks it and draws the Report pane
```

The app draws pack views only when **Settings → Views → Allow external reports** is on. It is off by
default, because turning it on runs code from the packs you open. The setting is
`view_plugins = true` in `~/.config/crucible-playbooks/config.toml`. Opening one pack with
`--view` draws its view whatever the setting is (see
[Developing against fixtures](#developing-against-fixtures)).

## Where the plugin goes

The app picks the first plugin file in `ui/` by name. Files in subfolders are ignored.

| File | What it is |
| --- | --- |
| `ui/<name>.js` | JavaScript source. The app compiles and runs it in a QuickJS engine. |
| `ui/<name>.wasm` | A WebAssembly module, built from Rust with the `crucible-view` crate. |
| `ui/<name>.wasm.b64` | The same module as base64 text. |

A controller stores a pack's files as text, so a pack you push to a controller carries its
plugin as `.js` or `.wasm.b64`, not as a binary `.wasm`. Encode a module with
`base64 -i ui/report.wasm -o ui/report.wasm.b64`.

A task can also write a plugin during a local run. It captures it as `<name>.view.js` or
`<name>.view.wasm`, and the app draws the newest one in place of the pack's.

## What a plugin exports

| Export | Required | What it does |
| --- | --- | --- |
| `inputs` | yes | The captured file paths the plugin reads, for example `["verdicts.json"]`. |
| `view` | yes | Takes a request for one run and returns a view. |
| `runsInputs` / `crucible_runs_inputs` | no | The paths it reads from each launch's newest run. |
| `runs` / `crucible_runs_view` | no | Takes the playbook's launches and returns a view for the runs page. |

The paths in `inputs` are the names that tasks list in `emits_files`. The app hands over each
task's copy of each path as a file: `path`, `task` (`task[key]` for an instance of a mapped
task) and `text`. If no task has captured any of them yet, the Report pane says so and the
plugin is not called.

A request for one run holds:

- `files`: the captured files.
- `params`: each control's value, by id. Empty until the reader changes one.
- `state` and `event`: for live views, below. Both are `null` otherwise.

A runs request holds `runs`, newest first. That is at most 50 of the launches the reader's
filters keep, fewer when their files are large. It also holds `total`, the number of launches
the filters keep. Each run has `id`, `status`, `started`, `cost_usd`, `origin`, `pack_version`,
`params` and the `files` its newest run captured.

The plugin answers with a view, or with an error string that the Report pane shows.

## Views

A view is a `title`, a `body` component, up to 12 `controls` drawn above it, and an optional
`live` block. A component is an object with one key, its name:

| Component | Draws |
| --- | --- |
| `stack`, `columns` | Children top to bottom, or side by side. A `columns` holds no table. |
| `section` | A body under a title the reader folds. |
| `tabs` | Tabbed bodies, each with an optional count. |
| `stats`, `meter` | Labelled values, or one value against a maximum. |
| `bars` | Stacked horizontal bars. |
| `plot` | Line or scatter series on linear, log or time axes, or over categories. |
| `histogram`, `heatmap` | Values counted into bins, or a shaded grid. |
| `flow` | A Sankey diagram of stages and ribbons. |
| `table` | A sortable table. A row's `detail` Markdown shows while the row is selected. |
| `grid` | A small table drawn whole. |
| `text`, `note`, `markdown`, `mermaid` | Prose, an empty or partial-data notice, Markdown, a diagram. |
| `canvas` | A 2D drawing made through the browser's canvas API. |

Colours are tones from the app's theme: `neutral`, `muted`, `good`, `warn`, `bad`, `info`. A
canvas also takes hex colours.

A table cell can link with `href`:

| Address | Opens |
| --- | --- |
| `https://...` | A web page. |
| `run:task/<task>` | A task of the run. |
| `run:file/<task>/<path>` | A file the task captured. |
| `launch:<id>`, `launch:<id>/task/<task>` | A launch of the playbook, or one of its tasks. |

A runs view may not use `run:` addresses.

`Cell.duration`, `Cell.bytes`, `Cell.percent`, `Cell.count` and `Cell.date` format a number
and keep the raw value, so the column sorts by the number. In Rust they are `Cell::duration`
and so on.

The app checks a view before drawing it and refuses one that breaks a limit. For example, a
view holds at most 2,000 components nested 8 deep, 500,000 table cells and 50,000 plot points.
The full list is `crucible_view::Limits::DEFAULT`.

### Controls

A control is a `select`, `toggle` or `range`. When the reader changes one, the app runs `view`
again with every control's value in `params`. Return each control with that value so it stays
put.

### Live views

A view with `live` is run again:

- every `tick_ms` milliseconds (50 to 3,600,000) while it is on screen,
- on one of up to six `keys` (`left`, `right`, `up`, `down`, `space`, `enter`) while it has
  focus,
- on a click on a rectangle that the canvas marked with `ctx.hit(x, y, w, h, id)`.

A plugin keeps nothing between calls. It returns what it needs in `live.state` (up to 64 KiB),
and the next request hands it back as `state`, with `event` set to `"tick"`, `{ "key": ... }`
or `{ "hit": id }`.

## Writing one in TypeScript

The app runs JavaScript, so compile TypeScript first. The types are in
`crucible-view/js/crucible-view.d.ts`. `Canvas` and `Cell` are globals. They can be used inside
functions, but not at the module's top level.

```ts
export const inputs = ["verdicts.json"];

export function view({ files, params }: ViewRequest): View {
  const verdicts = files.flatMap((f) => JSON.parse(f.text) as { key: string; verdict: string }[]);
  const shown = params.affected === true ? verdicts.filter((v) => v.verdict === "affected") : verdicts;
  return {
    title: `${shown.length} of ${verdicts.length} tickets`,
    controls: [{ toggle: { id: "affected", label: "Affected only", on: params.affected === true } }],
    body: {
      table: {
        id: "tickets",
        columns: [{ id: "key", title: "Ticket", kind: "mono" }, { id: "verdict", title: "Verdict", kind: "badge" }],
        rows: shown.map((v) => ({
          id: v.key,
          cells: [{ text: v.key }, { text: v.verdict, tone: v.verdict === "affected" ? "bad" : "good" }],
        })),
      },
    },
  };
}
```

```sh
npx -p typescript tsc --strict --target es2022 --module es2022 --lib es2022 \
  --outDir ui crucible-view/js/crucible-view.d.ts ui/report.ts
```

There is no `fetch`, `require`, DOM or timer. `console.log` output is shown only beside an
error, and a thrown error is shown in the Report pane with its stack.

## Writing one in Rust

Build a `cdylib` for `wasm32-unknown-unknown` that depends on `crucible-view`, and declare the
exports with `crucible_view::plugin!`:

```rust
use crucible_view::{Node, Request, Stat, Tone, View};

crucible_view::plugin!(inputs = ["verdicts.json"], view = report);

fn report(request: Request) -> Result<View, String> {
    Ok(View {
        title: "Verdicts".to_string(),
        body: Node::Stats {
            items: vec![Stat {
                label: "files".to_string(),
                value: request.files.len().to_string(),
                tone: Tone::Neutral,
            }],
        },
        controls: vec![],
        live: Default::default(),
    })
}
```

Add `runs_inputs = [...]` and `runs_view = <fn>` to the macro to also draw a runs view.
`request.select(id)`, `request.toggle(id)` and `request.range(id)` read control values. Off
`wasm32`, the macro only type-checks the functions, so `cargo test` runs the view code
natively.

```sh
rustup target add wasm32-unknown-unknown
cargo build --release --target wasm32-unknown-unknown
cp target/wasm32-unknown-unknown/release/<crate>.wasm ui/report.wasm
```

Build with `opt-level = "s"`, `lto = true`, `strip = true` and `panic = "abort"` to keep the
module small. A module may use up to 256 MiB of memory.

## Developing against fixtures

You don't need a run to work on a view. A pack keeps fixture files in `ui/fixtures/`, laid out
as a run captures them, `ui/fixtures/<task>/<path>`, and `--view` draws the pack's view from
them:

```sh
just view-dev examples/report-ts                          # a window with the view alone
just view-snap examples/report-ts report.png 1100x900     # the same view as a PNG
```

- `view-dev` opens a window that holds only the view. It redraws when the plugin or a fixture
  changes, so with `tsc --watch` or a `cargo build` loop running beside it, each save shows up.
  Controls, links and live views work as they do in the Report pane.
- `view-snap` draws the view without a window and crops the image to it. It waits for the
  plugin, so the image always holds the finished view.
- `--files <dir>` reads the captured files from another folder, such as a real run's
  `state/files`. A pack with no `ui/fixtures/` falls back to its `state/files`.
- `--runs <file>` draws the runs view instead, from a file shaped like a runs request:
  `{"runs": [...], "total": 4}`. The plugin gets the newest 50 launches, and of each only the
  files of `runsInputs`, as a controller would hand them over.
  `examples/report/ui/fixtures/runs.json` is one.
- `--view` starts from the app's default settings and saves nothing, so a snapshot comes out
  the same on any machine, and the config file stays untouched.

Paths are relative to where you run `just`. Extra arguments go to the app:
`just view-snap examples/report runs.png 1300x900 --runs examples/report/ui/fixtures/runs.json`.

Fixtures live in the pack and are committed with it, so keep them small and leave out
anything private.

## Checking a view

`crucible-view-check` runs the same checks the app runs. It reads a view, or a plugin's
`{"view": ...}` / `{"error": ...}` answer, on standard input:

```sh
cargo run -p crucible-view --bin crucible-view-check < view.json
cargo run -p crucible-view --bin crucible-view-check -- --runs < runs-view.json
```

It prints what the view holds, or why the app would refuse it.

To try a plugin file against a controller's runs without pushing the pack, start the app with
`CRUCIBLE_VIEW_PLUGIN=<file>`. The live run and runs pages are then drawn with that file in
place of the pack's.

## Examples

| Example | Shows |
| --- | --- |
| `examples/report` | A Rust plugin: a triage report with tables, charts, a flow and a canvas, plus a runs view. `just example-report-view` builds it, `just example-report-test` tests it. |
| `examples/report-ts` | The same report in TypeScript. `just example-report-ts-view` compiles it. |
| `examples/stack` | A live view: a falling-block game driven by ticks, keys and clicks. `just example-stack-view` builds it. |

The two report examples carry fixtures for both their view and their runs view, so
`just view-dev examples/report` shows the report straight away. `just view-dev examples/stack`
plays the game.
