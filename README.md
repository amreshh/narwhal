<p align="center">
  <img src="docs/logo.svg" width="150" alt="Narwhal logo">
</p>

<h1 align="center">Narwhal</h1>

<p align="center">
  A web file manager for Kubernetes volumes, styled after desktop file managers like KDE's Dolphin.
</p>

<p align="center">
  <strong>Icons, details and Finder-style columns, with Quick Look.</strong><br>
  <strong>Previews of photos, PDFs, source code and office documents.</strong><br>
  <strong>Confined to one folder: nothing outside it is reachable.</strong>
</p>

<p align="center">
  <a href="https://github.com/amreshh/narwhal/actions/workflows/ci.yaml"><img alt="CI" src="https://github.com/amreshh/narwhal/actions/workflows/ci.yaml/badge.svg?branch=main"></a>
  <a href="https://github.com/amreshh/narwhal/releases"><img alt="Release" src="https://img.shields.io/github/v/release/amreshh/narwhal?label=release&color=3daee9"></a>
  <img alt="Rust: axum + Leptos" src="https://img.shields.io/badge/Rust-axum%20%2B%20Leptos-b7410e?logo=rust&logoColor=white">
  <img alt="For Kubernetes volumes" src="https://img.shields.io/badge/for-Kubernetes%20volumes-326ce5?logo=kubernetes&logoColor=white">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-blue"></a>
</p>

<p align="center">
  One container, one port · a ~5 MB image · ~650 KB of gzipped WASM · documents read in the browser
</p>

<p align="center">
  <img src="docs/screenshots/columns.png" alt="The column view: one column per folder, with a preview of the selected photo">
</p>

## Contents

- [Features](#features)
- [Try it on your machine](#try-it-on-your-machine)
- [Run it in Kubernetes](#run-it-in-kubernetes)
- [Settings](#settings)
- [Security](#security)
- [API](#api)
- [How it works](#how-it-works)
- [Development](#development)
- [CI](#ci)
- [Not done yet](#not-done-yet)
- [License](#license)

## Features

### Browsing

- **Places panel** with the volume and its top-level folders (or a fixed list), plus a free-space meter.
- **Breadcrumb location bar**: click a segment to jump, click empty space (or Ctrl+L) to type a path.
- **Four view modes** (Ctrl+1–4): Icons (with image thumbnails and a zoom slider), Compact,
  Details (sortable columns), and **Columns**, a macOS Finder–style view:
  - one column per folder from the root down; click a folder and its contents open to the right
  - selecting a file shows a preview panel with its contents (images, video, audio, PDFs,
    and the start of text and source files) plus size, dates and Open/Download
  - Left/Right arrows move between columns, Up/Down within one
  - drag a column's edge to resize it (Alt+drag: all columns, double-click: fit the names)
  - drag items onto any folder in any column; right-click works in every column
- **Split view** (F3) with independent history per pane; drag between panes to move, hold Ctrl to copy.
- **Selection** like a desktop: click, Ctrl+click, Shift+click, arrow keys, Ctrl+A.
- **Filter bar** (Ctrl+I) and **recursive name search** (Ctrl+F), which says so when it couldn't show everything.
- Hidden files toggle, natural sorting (`file2` before `file10`), light/dark theme from the OS,
  view preferences remembered per browser, current folder kept in the URL (`#/Photos/2025`).
- Mouse back/forward buttons work; F1 lists every shortcut.

### Previews

- **Quick Look** (Space): a large preview of the selected item (images, video, audio, PDFs,
  text, office documents) that follows the arrow keys; Space or Esc closes it.
- **Source code** in the column view's preview and Quick Look, with syntax highlighting.
- **Office documents** in the column view and Quick Look: the text of Word documents (doc,
  docx, odt) with headings, lists and tables; the cells of spreadsheets (xls, xlsx, ods) with
  a tab per sheet; the text of each slide of presentations (ppt, pptx, odp). Documents are read
  in the browser, never on the server, and only their beginning is shown (500 rows × 40
  columns of a sheet).

### Files

- **File operations**: new folder/file, inline rename (F2), cut/copy/paste, delete,
  upload (button or drag files and folders from your desktop), download, open in a new tab.
- **Long copies, moves and deletions** run on the server in the background: a row above the status
  bar shows how far they are and can cancel them. They go on when the page is closed or a proxy times
  out, and a reloaded page shows them again.
- **Reliable uploads**: every file is checked against a SHA-256 checksum on the server and only
  appears once it has arrived intact; interrupted, stalled or damaged files are retried automatically
  (also after the network drops for a while). Several files go up in parallel (adjustable), and
  files added during an upload join its queue. Click the upload bar for each file's state, the
  speed and time left; any file (or all) can be cancelled there.
- **Trash**: Delete moves items to the Trash (with Undo); restore them to where they were, delete
  them for good, or empty it. Shift+Delete skips the Trash. Old items are removed after 30 days.
- **Properties** dialog with recursive folder size and permissions.

| | | |
|---|---|---|
| ![Icons view of a photo folder with thumbnails](docs/screenshots/icons.png) | ![Quick Look showing the Expenses sheet of a workbook](docs/screenshots/quicklook.png) | ![Dark theme: column view previewing a JavaScript file](docs/screenshots/dark.png) |
| Icons with image thumbnails (the zoom slider is in the status bar) | Quick Look on a spreadsheet, with a tab per sheet | The dark theme, which follows the OS, with a source file in the column view's preview |

## Try it on your machine

Each release is published as `ghcr.io/amreshh/narwhal:<version>`; `:0.2` is the newest 0.2.x.
**The published images are for amd64 (x86-64) only**; for ARM, build the image yourself (below).
To browse your Downloads folder at http://localhost:8080:

```sh
# Docker: run as your own user so the mounted folder is writable.
# 127.0.0.1 keeps it off your network: there is no login. NARWHAL_ALLOWED_HOSTS
# keeps websites you visit from reaching it through your browser.
docker run --rm -p 127.0.0.1:8080:8080 --user "$(id -u):$(id -g)" \
  -e NARWHAL_ALLOWED_HOSTS=localhost,127.0.0.1 \
  -v "$HOME/Downloads:/data" ghcr.io/amreshh/narwhal:0.2

# Rootless Podman: map your user to the image's UID 65532 instead
podman run --rm -p 127.0.0.1:8080:8080 --userns=keep-id:uid=65532,gid=65532 \
  -e NARWHAL_ALLOWED_HOSTS=localhost,127.0.0.1 \
  -v "$HOME/Downloads:/data" ghcr.io/amreshh/narwhal:0.2
```

The server listens on port **8080** inside the container, so the right-hand side
of `-p` must be `8080`. On SELinux hosts (Fedora, RHEL) add
`--security-opt label=disable`, or `:z` on the volume, to let the container read
the folder.

To build the image yourself:

```sh
docker build -t narwhal --build-arg NARWHAL_COMMIT="$(git rev-parse HEAD)" .
```

The build stage needs network access to crates.io and GitHub (Trunk downloads
`wasm-bindgen` and `wasm-opt` on first use). Your own build can be for ARM too:
`docker buildx build --platform linux/amd64,linux/arm64`. `:latest` is the
`dev` branch's newest build, to try out what's coming.

## Run it in Kubernetes

The published images run on amd64 nodes only. In a cluster that also has ARM nodes, add
`nodeSelector: { kubernetes.io/arch: amd64 }` to the pod, or run your own multi-arch build.

1. The manifests are an example and run `:latest`, the newest `dev` build. For a
   deployment you rely on, pin a [release](https://github.com/amreshh/narwhal/releases)
   in `deploy/deployment.yaml`. To run your own build, push it and set its name in
   `deploy/kustomization.yaml`.
2. `kubectl apply -k deploy`. Narwhal has no login, so this doesn't put it on
   the network yet. To try it on your machine at http://localhost:8080:
   `kubectl -n narwhal port-forward service/narwhal 8080:80`
3. To reach it from outside the cluster, follow the steps in
   `deploy/ingress.yaml`, which works with any ingress controller. **It has no
   login: put one in front of it** (see [Security](#security)).

`deploy/networkpolicy.yaml` lets only pods in the ingress controller's namespace
connect (set yours there), so that others in the cluster can't go around a login
in front of it. It needs a network plugin that enforces network policies.

To browse an existing volume instead of creating a new one, remove `pvc.yaml`
from the kustomization and set `claimName` in `deployment.yaml`.

The pod runs as UID/GID 65532 with a read-only root filesystem, no capabilities
and the `restricted` Pod Security level; `fsGroup` makes the volume writable.
With a ReadWriteOnce volume keep `replicas: 1` (strategy `Recreate`).

## Settings

| Variable | Default | Meaning |
|---|---|---|
| `NARWHAL_ROOT` | `/data` | Directory to serve. Nothing outside it is reachable. |
| `NARWHAL_ROOT_NAME` | `Storage` | Name shown for the root in the sidebar and breadcrumb. |
| `NARWHAL_READ_ONLY` | `false` | `true` rejects every write (upload, rename, delete, …). |
| `NARWHAL_TRASH` | `true` | `false` makes Delete remove items permanently (after a confirmation). Trashed items live in `.narwhal-trash` in the root, on the same volume. |
| `NARWHAL_TRASH_DAYS` | `30` | Items older than this are removed from the Trash (checked hourly); `0` = keep forever. |
| `NARWHAL_PLACES` | *(empty)* | Fixed sidebar entries: `Docs=/documents,Media=/media`. Empty = top-level folders. |
| `NARWHAL_UPLOAD_PARALLEL` | `3` | Default number of files the app uploads at once (1–16). Users can change it for their browser in the menu or the upload panel. |
| `NARWHAL_MAX_UPLOAD_MB` | `0` | Largest file that can be uploaded; `0` = unlimited. |
| `NARWHAL_STATIC_DIR` | `./static` | Built frontend (`/app/static` in the image). |
| `NARWHAL_ALLOWED_HOSTS` | *(empty)* | Comma-separated host names the server answers to, e.g. `files.example.com,localhost`. Other hosts get 403 (blocks DNS rebinding). Empty = any, with a warning at startup. `/healthz` is always allowed. |
| `NARWHAL_USER_HEADER` | *(empty)* | Request header in which your login proxy names the user, e.g. `X-Forwarded-User`, for the [activity log](#security). Set it only if the proxy always sets or removes that header: otherwise anyone can write any name there. |
| `NARWHAL_BIND` | `[::]:8080` | Listen address. The default accepts IPv4 and IPv6 (falls back to IPv4 if IPv6 is disabled); `0.0.0.0:8080` forces IPv4 only. |
| `RUST_LOG` | `info,tower_http=info` | Log filter. |

Invalid settings (e.g. a misspelled `NARWHAL_READ_ONLY=ture`) stop the server at startup
instead of silently falling back to a default.

The image also sets `NARWHAL_VERSION` (releases only, e.g. `1.2.3`) and
`NARWHAL_COMMIT`, the git commit it was built from. The menu's **About Narwhal**
shows both; a build without them is a development build.

## Security

- **There is no built-in login.** Anyone who can reach the Service can read and
  modify the volume. Put a login in front of it: your ingress controller's own,
  or a proxy such as oauth2-proxy. `NARWHAL_READ_ONLY=true` stops changes, not reading.
- Write requests from other sites are refused (checked with the browser's
  `Sec-Fetch-Site` / `Origin` headers), so a malicious page cannot upload or
  delete with your login.
- **Set `NARWHAL_ALLOWED_HOSTS`** to the host names you use, also on your own machine.
  Without it, a malicious website can point its own domain at the server's address (DNS
  rebinding) and then read and delete files through your browser. Pages are sent with `X-Frame-Options: DENY`.
- All paths are resolved against the root; `..` is rejected and symlinks that
  point outside the root are refused. Folders are opened one name at a time and
  every operation works on the opened folder, so swapping a folder for a symlink
  while a request runs can't lead outside the root either.
- The app's pages are sent with a strict `Content-Security-Policy` (only its own
  scripts), `nosniff` and `Referrer-Policy: no-referrer`.
- Files opened "in a new tab" are served with `Content-Security-Policy: sandbox`
  and `nosniff`, so an uploaded HTML or SVG file cannot run scripts against the app.
  PDFs are the exception (browser PDF viewers refuse sandboxed pages and isolate
  PDF scripts themselves); only the app itself may embed them, for the preview.
- Uploads are written to a hidden temp file and renamed into place; name clashes
  get ` (1)`, ` (2)`… suffixes rather than overwriting. Uploads, copies, moves and
  renames never replace an existing file. This also holds on network storage and with
  several replicas, as long as the filesystem has hard links (NFS and CephFS do).
- Copies are made under a hidden temp name too, so a copy that fails, or is cut off by
  a restart, never looks like a finished one. Leftovers are removed after a day.
- Uploads are on disk before the server confirms them. So is the copy when something
  moves to another volume, before the original is deleted.
- What moves to the Trash has its record (where it was, and when it was deleted) on disk
  first. If a record gets damaged anyway, the item is listed under its id and is restored to
  the root. A folder that was only partly deleted for good (cancelled, or cut off by a
  restart) is marked as such and can't be restored, only deleted.
- **Activity log**: every change (uploads, new files and folders, renames, copies, moves,
  deletions, restores) is a line in the server's log with the target `activity`, with the user if
  `NARWHAL_USER_HEADER` is set. `RUST_LOG=info,activity=off` turns it off.
- The Trash is only reachable through its own API, also when a symlink in a folder
  leads back to the root.

## API

All endpoints take and return JSON; paths are virtual (`/` = the root). Names that
aren't valid UTF-8 have private-use characters in their `path` (U+10FE80–U+10FEFF for
the bytes 80–FF): send paths back as you got them. `name` is only for display.

| Method | Path | Body / query |
|---|---|---|
| GET | `/api/info` | volume name, read-only flag, disk usage, places, upload limit |
| GET | `/api/list?path=` | folder listing |
| GET | `/api/search?path=&q=` | recursive name search: `{ "entries": [...], "partial": … }`; `partial` if there may be more (over 500 results, or over 500,000 entries to look at) |
| GET | `/api/size?path=` | recursive size; `partial` if there are too many entries (over 500,000) to count all |
| GET | `/api/download?path=[&inline=true]` | file download (supports Range) |
| PUT | `/api/upload?path=&rel=&size=&sha256=[&retry=true]` | one file as the raw body; `rel` may include folders (created as needed); kept only if size and SHA-256 match. 413 if it's over the limit, 507 if it doesn't fit on the disk |
| GET | `/api/upload/check?path=&rel=&size=[&sha256=]` | whether an upload could work: 413 or 507 if not. With `sha256`, answers with the file's path if it is there already, else `null` |
| POST | `/api/mkdir`, `/api/touch` | `{ "path": parent, "name": … }` |
| POST | `/api/rename` | `{ "path": …, "new_name": … }` |
| POST | `/api/transfer` | `{ "paths": [...], "dest": folder, "op": "copy" \| "move" }` — a job |
| POST | `/api/delete` | `{ "paths": [...] }` — deletes permanently; a job |
| GET | `/api/trash` | items in the Trash (id, original path, deletion time, `partial` if only a part is left) |
| POST | `/api/trash` | `{ "paths": [...] }` — move to the Trash; a job, whose report's `ids` are the Trash ids |
| POST | `/api/trash/restore` | `{ "ids": [...] }` — put back; a job, whose report's `ids` are the restored paths |
| POST | `/api/trash/purge` | `{ "ids": [...] }` — delete for good; a job |
| POST | `/api/trash/empty` | empty the Trash; a job |
| GET | `/api/jobs/{id}` | how far a job is |
| POST | `/api/jobs/{id}/cancel` | cancel a job |
| GET | `/healthz` | liveness/readiness |

Requests marked "a job" answer within about a second with the job's state: its `id`, how
much is done (`items_done` of `items`, `entries`, `bytes`), and its `report` (`done`, `errors`,
`ids`, `cancelled`), which is `null` until it has ended. Ask `/api/jobs/{id}` until then. Outcomes are kept for 10 minutes. Jobs live in the server's
memory: a restart cancels them, and with several replicas a client has to stay with one
(sticky sessions).

## How it works

The UI is Rust compiled to WebAssembly ([Leptos](https://leptos.dev)); the backend is a small
[Axum](https://github.com/tokio-rs/axum) server that confines every operation to one root
directory (your PVC).

```
browser ── frontend (Leptos → WASM): views, previews, uploads
  │          office documents are read here (office/ compiled to WASM)
  │
  │  JSON under /api, downloads with Range, uploads as raw bodies + SHA-256
  ▼
server (axum, one static musl binary): the API and the frontend's files
  │  every path resolved inside the root, a folder at a time
  ▼
NARWHAL_ROOT (your PVC), with the Trash in .narwhal-trash
```

```
shared/     serde types used by both sides (Entry, Listing, requests…)
server/     Axum API + static file serving         → binary `narwhal`
frontend/   Leptos CSR app built with Trunk        → frontend/dist
              (src/columns.rs is the column view)
office/     reads office documents for the previews (used by the frontend)
fuzz/       fuzz targets for the document readers
deploy/     Kustomize manifests (namespace, PVC, Deployment, Service, NetworkPolicy;
              an Ingress to fill in)
Dockerfile  multi-stage build → scratch runtime image
```

Design notes:

- **Documents never reach the server to be read.** The readers in `office/`
  are compiled into the frontend, and only a document's beginning is shown
  (500 rows × 40 columns of a sheet). They're fuzzed with random and malformed
  files (`fuzz/`).
- **Uploads that arrive intact or not at all.** Each file goes up as one
  request with its size and SHA-256; the server writes it to a hidden temp
  file and renames it into place only when both match, so a half-sent file
  never shows up in a folder.
- **An image with nothing else in it.** The runtime image is built
  `FROM scratch`: just the server (a static musl binary) and the frontend, with
  no operating system files at all (no shell, C library, CA certificates or
  time zone data). Its health check (`narwhal healthcheck`, which asks
  `/healthz`) is the binary itself, and shows in `docker ps`.

## Development

Requirements: Rust (stable), the `wasm32-unknown-unknown` target and [Trunk](https://trunkrs.dev).

```sh
rustup target add wasm32-unknown-unknown
cargo install trunk --locked           # or download a release binary

# 1. build the UI once
cd frontend && trunk build --release && cd ..

# 2. serve a folder of your choice
NARWHAL_ROOT=$HOME/some-folder NARWHAL_STATIC_DIR=frontend/dist cargo run -p narwhal-server
# → http://localhost:8080
```

For UI work with live reload, run the server as above and in another terminal
`cd frontend && trunk serve` (port 8081; `/api` is proxied to 8080).

```sh
# tests: path traversal, symlink escape and races, copy/move/rename/delete,
# uploads and downloads, Trash, search, naming, document formats, text encodings
cargo test -p narwhal-server -p narwhal-shared -p narwhal-office -p narwhal-frontend

# the document readers on your own files
OFFICE_SAMPLES=some/folder cargo test -p narwhal-office samples -- --ignored --nocapture

# formatting and lints, as CI checks them (cargo install leptosfmt: it formats
# the markup in view! macros)
cargo fmt --all && leptosfmt frontend/src
cargo clippy -p narwhal-server -p narwhal-shared -p narwhal-office --all-targets
cargo clippy -p narwhal-frontend --target wasm32-unknown-unknown

# code coverage, as in a pull request's comment (cargo install cargo-llvm-cov,
# rustup component add llvm-tools-preview)
cargo llvm-cov -p narwhal-server -p narwhal-shared -p narwhal-office -p narwhal-frontend --open

# fuzzing the document readers (nightly Rust, cargo install cargo-fuzz);
# targets: parse, zip_parts, cfb_streams
cp Cargo.lock fuzz/ && cargo +nightly fuzz run zip_parts
```

## CI

Every push and pull request runs one pipeline, `ci`:

- **push to `dev`**: the tests, then the image build (`:latest`, to try out)
- **pull request**: the tests (and their code coverage), `lint`, `security`, a
  short `fuzz` run (when the document readers changed) and GitHub's dependency
  review side by side, then the image build and a smoke test that starts it and
  checks `/healthz`, the app's page and the API. Once it passes, the image is
  pushed for the release (not from forks). A comment on the PR sums up the
  results: the code coverage by crate, how it changed from the base branch and
  how much of the changed code the tests run, the dependency review, hadolint
  and zizmor findings, and the smoke test's checks
- **push to `main`**: the release, with no checks: the branch rules only merge a pull
  request whose checks passed, up to date with `main`. The image the pull request
  tested gets the new version set in it (the same layers, nothing rebuilt) and is
  pushed with the version's tags (built fresh only when there's none), plus a git tag
  and a GitHub Release whose notes list what changed by area: each pull request
  once, by its title, with those of its commits that say more
- **tag `v1.2.3`**: every check, then the image with that version (a manual release)

Changes to only the docs (Markdown files and `docs/`) skip the tests, build and
release once the rest of the code has passed them. A pull request still runs the
quick checks, the spell check among them. Changes to only `.github/` (and the docs)
are checked and built like any other, but release nothing: the image would be the
same. They're in the notes of the next release.

The Rust jobs restore the dependencies they compiled before from the Actions
cache, and only `main` saves it: after a merge, a `cache` job compiles what the
tests and clippy compile, so every pull request, Dependabot's too, starts from
`main`'s compiled dependencies, also on its first run. (A pull request can't
read another one's caches.) The image build's layers are cached in GHCR, and
the tools CI installs itself are release binaries checked against their
SHA-256, rather than compiled.

| Workflow | What it does |
| --- | --- |
| `ci` | The pipeline. Its dependency review fails a pull request that adds a dependency (a crate or an action), or changes one to a version, with a known HIGH/CRITICAL vulnerability, unless a maintainer bypasses it in `.github/dependency-review.yaml` (with a reason). Its `checks` job is the one to require in branch rules |
| `lint` | rustfmt + leptosfmt, clippy, typos, actionlint, hadolint, kubeconform |
| `security` | zizmor (workflow security); also weekly |
| `codeql` | CodeQL code scanning of the Rust code and the workflows, on pull requests to `main`, pushes to `main` and weekly. The branch rules require its results |
| `fuzz` | Fuzzes the document readers: a minute per target in `ci` when they, their dependencies or the fuzzing changed, 10 minutes weekly |
| `labeler` | Labels pull requests by the areas of the code they change (`.github/labeler.yaml`); release notes list the pull requests (and the commits that say more than their titles) by the same areas |

hadolint and zizmor fail the checks on any finding; their findings are tables in
the run summary and the PR comment. The coverage is the run's `coverage-report`
artifact too, down to each line. Code scanning (Security → Code scanning) has
CodeQL's results, and zizmor's too. Vulnerabilities found later in released
dependencies show up as Dependabot alerts (GitHub emails you), and Dependabot
opens a pull request with the fix when there is one. Actions
are pinned to commits and the Dockerfile's base images to digests; Dependabot
keeps both up to date.

## Not done yet

- **A ready-made login for Kubernetes**: manifests that put a proxy such as oauth2-proxy
  between the ingress and Narwhal, so that it works the same with any ingress controller.
- **Server-side thumbnails**: thumbnails are the original images (lazy-loaded, ≤25 MB each),
  not resized on the server.
- **Downloading a folder** as an archive.

## License

[MIT](LICENSE)
