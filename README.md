# qrtx

Connect two computers by scanning a QR code on each with your phone.

Each computer shows a QR code. Your phone scans both and introduces them, then
they connect directly to each other over [iroh](https://iroh.computer):
end-to-end encrypted, with NAT hole punching and a relay as fallback. Your data
never goes through the phone or the website. Inspired by
[dumbpipe](https://github.com/n0-computer/dumbpipe).

Works on Linux and macOS, x86-64 and arm64. For files and text, either side can
also be a browser.

## Using qrtx.lol

`curl https://qrtx.lol` prints a short version of this section.

**SSH into a machine** (one session, no open ports):

```sh
curl -fsSL https://qrtx.lol/sshd | sh                      # on the server
curl -fsSL https://qrtx.lol/ssh | sh -s -- me@myserver     # on your laptop
```

**Send files or text**, nothing to install:

```sh
curl -fsSL https://qrtx.lol/send | sh -s -- photos/ *.txt  # sender
curl -fsSL https://qrtx.lol/recv | sh                      # receiver
```

**In a browser:** [qrtx.lol/#send](https://qrtx.lol/#send) and
[qrtx.lol/#recv](https://qrtx.lol/#recv) show a QR code too, and pair with the
commands above or with another browser. Or scan just one code, and the page
offers to be the other side itself.

**Install** and use it for anything else:

```sh
curl -fsSL https://qrtx.lol/install | sh

qrtx send *.jpg photos/                        # machine A: send files/dirs
qrtx recv                                      # machine B: into the current dir
qrtx send -t 'some text'                       # or text (`-t -` reads stdin);
                                               # `qrtx recv` prints it
tar c dir | qrtx                               # or any pipe; the other
qrtx | tar x                                   # side runs plain `qrtx`

qrtx listen-tcp --host localhost:5432          # machine A: share a TCP port
qrtx connect-tcp --addr 127.0.0.1:5432         # machine B: use it locally
```

**Then pair them:** scan one QR code with your phone's camera app. That opens
qrtx.lol. Scan the other code from that page. Done.

Notes:

- `qrtx send` takes files and directories; directories ask for confirmation
  first (`-y` skips). `qrtx recv DIR/` picks where files land, `qrtx recv NAME`
  renames a single file. Files are written as `.part` and renamed once
  complete; existing files are never overwritten without `--force`.
- Browsers can't open direct connections, so transfers with one go through a
  relay, still end-to-end encrypted. Received files stay in memory until you
  save them, so use the command line for really big ones.
- To run anything else once without installing, use
  `curl -fsSL https://qrtx.lol/run | sh -s -- <args>`.
- `qrtx sshd` lets in one connection, then exits.
- `qrtx ssh` runs your normal `ssh` with qrtx as its proxy, so ssh options and
  host key checks work as usual. `myserver` is only the name the host key is
  saved under.
- No phone, but you can copy-paste between the machines? Each command prints a
  `--connect` line under its QR code; run that on the other machine instead of
  scanning.
- `qrtx --help` lists everything.

## Self-hosting

The site is plain static files, with no server-side code. To host your own:

```sh
# needs Rust 1.91+, plus:
rustup target add wasm32-unknown-unknown x86_64-unknown-linux-musl aarch64-unknown-linux-musl
cargo install wasm-bindgen-cli --locked --version 0.2.129   # must match Cargo.lock
cargo install cargo-zigbuild && pip install ziglang          # to cross-compile Linux binaries

export QRTX_SITE=https://qrtx.example.com
./build.sh            # builds everything into ./site
```

`QRTX_SITE` goes into the install scripts (where to download from) and into
the binaries (where the QR codes point).

macOS binaries have to be built on a Mac. With the same `QRTX_SITE`, run:

```sh
./build.sh bin aarch64-apple-darwin x86_64-apple-darwin
```

Then copy the resulting `site/dl/qrtx-darwin-*.gz` into your `site/dl/` and run
`./build.sh checksums`.

Upload the `site/` directory to any static host that serves HTTPS (the phone
camera only works on HTTPS pages). Users then run
`curl -fsSL https://qrtx.example.com/install | sh`.

Other commands:

```sh
./build.sh serve     # try it locally on http://localhost:8000
./build.sh test      # end-to-end test (needs chromium and node)
```

`.github/workflows/site.yml` builds all platforms, tests them, and deploys to
GitHub Pages.

## How it works

1. Each machine starts an iroh endpoint. Its QR code holds the endpoint's public
   key, its relay, and a one-time secret. These sit in the URL `#fragment`, so
   they never reach the web server.
2. The web page runs iroh in the browser (compiled to wasm). It dials each
   machine, checks the key from the code, and proves it saw the code by sending
   the secret.
3. It tells each machine about the other. They connect directly. Each machine
   only accepts the peer it was introduced to, and only one pairing per run.

A page that sends or receives does the same as a machine would, with a new
secret for each code it shows.

The code is in `crates/proto` (QR format and protocol), `crates/cli` (the
`qrtx` binary), `crates/web` (the browser side), and `site/` (the page).
`scripts/qrtx.sh` is the template for `/run`, `/install`, `/send`, `/recv`, `/ssh` and `/sshd`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
