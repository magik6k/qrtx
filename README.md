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
commands above or with another browser. Or they scan the other side's code and
go straight there: photos from your phone to `qrtx recv` on a computer, say.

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

## Relays

When the machines can't connect directly, the tunnel goes through an
[iroh relay](https://docs.iroh.computer/concepts/relays) (it only ever sees
encrypted data). qrtx uses its own, `relay.qrtx.lol`, which carries up to
**1 GB per transfer and 10 GB per IP per day**. n0's public relays are shared by
everyone using iroh and throttle relayed traffic after the first MB or so, so a
machine or page only goes with them if it can't get onto the qrtx relay within a
few seconds (or has used up its allowance there), and says so.

For bigger transfers, run your own relay and point qrtx at it. It's then used
for the tunnel whenever both sides can reach it:

```sh
qrtx send big.iso --relay relay.example.com             # TLS, port 443
qrtx send big.iso --relay 'relay.example.com?token=T'   # one that wants a token
qrtx send big.iso --relay 192.168.1.10                  # plain HTTP, port 3340
```

`QRTX_RELAY` does the same. On the page, it's under *relay* below the scan
button, and applies to the machines the page pairs (browsers only reach relays
over TLS). A bare IP address means plain HTTP, as with `iroh-relay --dev`
(port 3340 unless given). Any iroh relay works:

- [`iroh-relay`](https://crates.io/crates/iroh-relay)
  (`cargo install iroh-relay --features server`).
- `qrtx-relay` from this repo, which runs `relay.qrtx.lol`: iroh's relay plus a
  shared token and limits per session (one qrtx run) and per client IP per day,
  with a Let's Encrypt certificate once its hostname points at it:

  ```sh
  curl -fsSL https://qrtx.lol/dl/qrtx-relay-linux-amd64.gz | gunzip > qrtx-relay
  chmod +x qrtx-relay
  ./qrtx-relay --hostname relay.example.com --public-ip 203.0.113.7 --token T \
      --session-limit 1GB --daily-limit 10GB     # ports 80, 443 and UDP 7842
  ./qrtx-relay --tls none --http 0.0.0.0:3340 --token T    # LAN, no TLS
  ```

  `deploy/qrtx-relay.cloud-init.yaml` sets one up as a systemd service on a
  fresh Debian VM.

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
the binaries (where the QR codes point). `QRTX_RELAY_URL` and
`QRTX_RELAY_TOKEN` bake in your own relay in place of the qrtx one (an empty
URL leaves it out).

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
3. It picks a relay for the tunnel from the relay latencies both reported, then
   tells each machine about the other: first the one that accepts, which waits
   on that relay (with a new endpoint if it's not its own), then the one that
   dials it there. They go direct if they can. Each machine only accepts the
   peer it was introduced to, and only one pairing per run.

A page that sends or receives does the same as a machine would, with a new
secret for each code it shows.

The code is in `crates/proto` (QR format, protocol, relay choice), `crates/cli`
(the `qrtx` binary), `crates/web` (the browser side), `crates/relay`
(`qrtx-relay`), and `site/` (the page).
`scripts/qrtx.sh` is the template for `/run`, `/install`, `/send`, `/recv`, `/ssh` and `/sshd`.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT), at your option.
