# openxbdm

Clean-room Rust reimplementation of the Xbox 360 [XBDM][xbdm] (Xbox Debug Monitor): a client library and CLI, and a server that replaces the monitor on the console.

[xbdm]: https://xboxdevwiki.net/Xbox_Debug_Monitor

## tl;dr

- `openxbdm.xex` is a drop-in replacement for XBDM.
- SMBv2 and v3 are supported by the server. Connect with username `xbox` and no password. Supports NTLMv2 with AES-128-GCM.
- Client library provides sync/async modes and has a sans-io core that can be used in flexible and weird environments (like [my hex editor](https://github.com/landaire/hxy)).
- Client library has an FFI crate which can be used to generate bindings for any target language supported by [diplomat](https://github.com/rust-diplomat/diplomat).
- `kdnet` supported and a `kdnet` to `gdbstub` bridge is provided, so you can debug your console with `gdb` or `lldb`.
- There is a `xeedee` cli which provides some features wrapping the client library for interacting with the devkit.
- `xeedee-controller` relays a host gamepad or timed controller script to a console.

## Releases

Nightly releases use immutable `nightly-<commit>` tags and are built only when the default branch commit has not been published already.

Release artifacts:

- `openxbdm-boot-guard-<version>.xex`: the console module for `DEVKIT:\FlashEx\xbdm.xex` on a development kit which has some startup safety checks to avoid accidentally killing xbdm connectivity if something goes wrong.
- `openxbdm-retail-dashlaunch-<version>.xex`: the DashLaunch plugin for a patched retail console.
- `openxbdm-<version>.xex`: the console module if you're deploying using the kernel debugger host (temp). For Linux x86_64, macOS arm64 and Windows x86_64:
- `xeedee-<version>-<target>`: the `xeedee`, `openxbdm-kd`, and `xeedee-controller` executables.
- `xeedee-ffi-<version>-<target>`: the `openxbdm-ffi` shared and static libraries and their C++ headers.

## Xbox 360 module

`buck2 build -m ppc64-ilp32 //xbox360:openxbdm` builds `openxbdm.xex` for a development kit. `buck2 build -m ppc64-ilp32 //xbox360:openxbdm-retail-dashlaunch` builds `openxbdm-retail-dashlaunch.xex` for a patched retail console running DashLaunch.

The development XEX2 header is in [xbox360/xex.toml](xbox360/xex.toml). The retail header is in [xbox360/xex-retail-dashlaunch.toml](xbox360/xex-retail-dashlaunch.toml).

Development loop, without writing the console disk: with kdnet enabled, run the kernel debugger host and reboot the console. The kernel then loads the module from the host:

```text
openxbdm-kd host --file "host:\Device\Harddisk0\Partition1\DEVKIT\FlashEx\xbdm.xex=$(buck2 build -m ppc64-ilp32 //xbox360:openxbdm --show-simple-output)"
```

Stopping the host and rebooting returns to stock XBDM from flash. Placed at `DEVKIT:\FlashEx\xbdm.xex` the boot-guard build also loads in place of the flash monitor and removes that file at startup. Read the hazards and recovery in `DEVELOPING.md` before using that method.

The retail build is a DashLaunch plugin, not a flash replacement. It requires the verified retail kernel and patched-memory environment in [`docs/re-notes/retail-dashlaunch.md`](docs/re-notes/retail-dashlaunch.md).

## Kernel debugger (openxbdm-kd)

`openxbdm-kd` talks to the kernel debugger over the kdnet UDP transport and serves GDB.

Enable kdnet with stock XBDM (`kdnet set IP=<host> Port=50000`, `kdnet enable`, reboot).

    openxbdm-kd [--no-timeout] listen [--passive] [--log-file kd.log]
    openxbdm-kd [--target 169.254.59.14] break
    openxbdm-kd mem 0x80040000 64
    openxbdm-kd gdbserver [--listen 127.0.0.1:2159] [--registers 64|32] [--stop-on-load IMAGE] [--gdb-command FILE]
    openxbdm-kd host [--file CONSOLE_PATH=LOCAL_PATH] [--stop-on-load IMAGE]
    openxbdm-kd reboot

Without `--target` the address is learned from the kernel's beacon. While the tool is attached the kernel waits for it at every print, module load and stop.

Pass `--no-timeout` without `--target` to wait indefinitely for the first
kernel beacon instead of ending discovery after ten seconds.

The `host` command keeps the console running while attached. It continues every event, prints debug output and module loads, and answers the kernel's host file requests.

`host` stays while the console starts again: in the second stage of a development kit's boot, after a reboot, and after a crash, whose dump it waits for. It serves the same `--file` list to every kernel and prints `target restarted at ADDRESS, new session`. A kernel can get another address than the one before it. `host` goes to another address only if it belongs to the same hardware (Ethernet) address, on the local network, and the kernel before ended or is silent. A kernel that starts elsewhere is reported and not served. If no kernel is heard for 20 s after the last one ended, `host` prints a line that begins with `WARNING`: a console that is on then uses its own files until it is restarted.

kdnet has no authentication. Any machine on the local network can send with the addresses of the console and then read every file given with `--file`, so use `host` only on a network that you trust. With `--target` or `OPENXBDM_KD_TARGET`, `host` stays at one address. That narrows who can ask, but an address can be forged as well.

Each module load asks the host first with a path such as `host:\Device\Flash\xbdm.xex`. Every requested path is printed, and if something catches your eye you can use `--file` to serve that path (compared case-insensitively) from a local file. Other paths are answered as not found and the kernel loads from its own devices.

To boot XBDM from a local image:

    openxbdm-kd host --file 'host:\Device\Flash\xbdm.xex=xbdm.xex'

`--stop-on-load xbdm.xex` keeps the console stopped at that image's load, after it is mapped and before its entry point runs, and reads commands from standard input: `mem ADDRESS [LENGTH]`, `write ADDRESS HEXBYTES` and `continue` (end of input also continues). `--log-file` appends every received datagram in the `listen --log-file` format.

### GDB and LLDB

`gdbserver` serves one debugger (any GDB or LLDB with PowerPC support), then lets the console run.

- Every processor (hardware thread) is a thread of the debugger. A stop freezes all of them.
- Debug output and module loads appear in the debugger console while the console runs.
- `--stop-on-load debugprobe.xex` stops the console when that image loads, after it is mapped and before its entry point runs, so you can set breakpoints first. Launch the title after `gdbserver` starts.

`--stop-on-connect` keeps the attachment stop while waiting for GDB or LLDB.
Start it before a boot to stop at the first safe KD attachment point:

    openxbdm-kd --no-timeout gdbserver --stop-on-connect

- The registers are 64-bit, as on the processor. Titles compiled as 32-bit PowerPC, such as those built with [xenon-forge](xenon-forge), need `--registers 32`: GDB loads a 32-bit ELF only then, and both debuggers unwind 32-bit stack frames with it. A register write in that mode keeps the high word.

Load the title's ELF before you connect so the debugger has its symbols and source. xenon-forge titles have `[gdb]` and `[lldb]` subtargets that do this, including the standard library source. Run the debugger from that project's root, since the source paths are relative to it:

    openxbdm-kd gdbserver --registers 32 --stop-on-load stdhello.xex
    gdb -x "$(buck2 build //examples/stdhello:stdhello[gdb] --show-simple-output)" \
        -ex 'target remote 127.0.0.1:2159'
    lldb -s "$(buck2 build //examples/stdhello:stdhello[lldb] --show-simple-output)" \
        -o 'gdb-remote 127.0.0.1:2159'

Without a symbol file, start GDB with `-ex 'set endian big'`.

- Registers, memory, software breakpoints, single step, `next`, `finish`, interrupt and detach are supported.
- One hardware watchpoint (`watch`, `rwatch` or `awatch`) is supported. It must lie within one aligned 8-byte doubleword, such as `watch -l *(unsigned int *)0x80230ee4`.
- A step or continue runs every processor, as the kernel resumes them all. Use `set scheduler-locking step` so that `next` follows one processor. Other processors then pass the debugger's breakpoints without stopping. Without it, another thread can pass a breakpoint the debugger lifted to step a thread over it.
- Detaching removes breakpoints and the watchpoint and resumes the console.
- Breakpoints and steps inside code that the kernel debugger itself runs, such as DPC queueing (`KeInsertQueueDpc`), IRQL changes (`KfRaiseIrql` at `0x8009aa78`) and the network transport, re-enter the debugger and hang the console. The kd poll path at `0x801b4990` is one such place. `next` over a call to such code is safe.
- Single step through MSR.SE stops the console with bug check 0x2b.
- LLDB releases (21 and earlier) have three defects with 32-bit PowerPC titles: they cannot unwind out of a function that saves no registers, they show values held in several registers with their bytes reversed, and with `--registers 64` they cannot unwind 32-bit frames. GDB has none of them. An LLDB with fixes for all three works with both register widths.


`--gdb-command FILE` launches GDB after the listener and target stop are ready,
sets the selected PowerPC register architecture and big-endian byte order,
connects it to the server, and runs `FILE`. Use `--gdb PROGRAM` when the
executable is not named `gdb`. GDB inherits the command's standard streams, so
one redirection records the debugger host and GDB output together:

    openxbdm-kd --no-timeout gdbserver --stop-on-connect \
        --gdb-command boot.gdb > boot.log 2>&1

The command file must detach or quit when its trace is complete. On debugger
launch or command failure, `gdbserver` removes its breakpoints and resumes the
console before returning an error.

### Function-entry trace

`function-trace` replaces each listed four-byte function entry with a trap,
records each hit, executes the replaced instruction with temporary
breakpoints, and installs the entry trap again. `--once` removes each entry
trap after its first hit. The output is tab-separated: sequence number,
address, processor, thread, and name.

The point file has one `ADDRESS NAME` pair per line. Blank lines and lines
starting with `#` are ignored. Repeated addresses attach aliases to one trace
point:

    openxbdm-kd --no-timeout function-trace \
        --reboot-first \
        --points 16547-trace-points.txt \
        --output /tmp/16547-function-trace.tsv \
        --until-load xshell.xex --once

`--reboot-first` attaches without installing traps, reboots through KD, waits
for the fresh kernel, and then starts the trace. Without it, start the command
while the console is powered off, then power it on.

The command holds the first stop, installs the trace points, and resumes the
console. Loading the selected image or pressing Ctrl-C stops the console,
restores every installed instruction, flushes the trace, and resumes it.

The point file must omit the breakpoint exception dispatch path, the kernel
debugger, and every function the debugger can call while servicing memory,
breakpoint, and continue requests. A trap in one of those paths can prevent the
request reply and leave the console stopped. The parser rejects the three
named breakpoint dispatch functions and their known 16547 addresses, but the
caller must provide the complete build-specific dependency exclusions. A
process kill or host failure can also prevent restoration; power-cycle the
console before running code from that image again. The command cannot observe
execution before KD attaches and the points are installed.

## Client

Every wire verb is a type implementing [`openxbdm_client::Command`]. You hand one
to `Client::run` and get back the decoded `Output` associated type.

```rust,no_run
use openxbdm_client::Client;
use openxbdm_client::commands::{DbgName, DirList};
use openxbdm_client::transport::tokio::connect;

#[tokio::main]
async fn main() -> openxbdm_client::Result<()> {
    // `connect` returns a `Compat<TcpStream>` that implements the
    // `futures_io` traits the client needs.
    let transport = connect("192.168.1.26:730").await?;
    let mut client = Client::new(transport).read_banner().await?;

    // Single-line response -> String.
    let name: String = client.run(DbgName::Get).await?;
    println!("console name: {name}");

    // Multi-line response -> Vec<DirEntry> with typed fields.
    let entries = client.run(DirList { path: r"DEVKIT:\".into() }).await?;
    for entry in entries {
        println!(
            "{:<40} {:>10} {}",
            entry.name,
            entry.size,
            if entry.is_directory { "DIR" } else { "FILE" },
        );
    }
    Ok(())
}
```

If you need a verb that doesn't have a typed wrapper yet, drop down to
`client.send_line("any xbdm verb").await?` for the raw `Response`.

Or use the CLI:

```
cargo install --path openxbdm/cli
xeedee -H 192.168.1.26 systime
xeedee -H 192.168.1.26 file ls 'DEVKIT:\'
xeedee -H 192.168.1.26 file get 'DEVKIT:\my-capture.xbm'
xeedee -H 192.168.1.26 dump-module xboxkrnl.exe /tmp/xboxkrnl.exe
```

### Raw storage

`xeedee disk` reads a console's disks and memory units sector by sector with `gethddblk`. It never writes. You can list devices, read bytes, or copy a whole device to an image file:

```
xeedee -H 192.168.1.26 disk devices '\Device\BuiltInMuSfc'
xeedee -H 192.168.1.26 disk read '\Device\BuiltInMuSfc' 0 0x200
xeedee -H 192.168.1.26 disk pull '\Device\Harddisk0\Partition1' hdd.bin
```

A pull records its finished 4 MiB segments in `hdd.bin.progress`. If it stops, run it again with `--resume` to continue where it left off.

Without device names, `disk devices` probes only hard disk partitions and memory units. Do not name `\Device\Flash`: `gethddblk` on it stopped the console's kernel.

You can also inspect a device's partitions and FATX volumes in place, without pulling an image first. These run the read-only commands of `fatxtool` from [acceleration](https://github.com/landaire/acceleration):

```
xeedee -H 192.168.1.26 disk partitions '\Device\Harddisk0\Partition0'
xeedee -H 192.168.1.26 disk fatx '\Device\BuiltInMuSfc' list --deleted
xeedee -H 192.168.1.26 disk fatx '\Device\Harddisk0\Partition0' --partition Partition1 info
xeedee -H 192.168.1.26 disk fatx '\Device\BuiltInMuSfc' extract /DataRec360.xex DataRec360.xex
```

`disk fatx` also has `extract-all`, `scan` and `recover`. Extracted and recovered files are written on your computer.

In Rust, `openxbdm_client::disk::RemoteDisk` presents a device as an [`fskit`](https://crates.io/crates/fskit) `AsyncReadAt` source, so parsers can read a live device without an image.

## Controller relay

Run the GPUI controller relay and enter the console IP address or hostname:

```text
buck2 run //openxbdm/controller:xeedee-controller-bin
```

Select a connected hardware controller to relay its current state. Select a JSON script to queue timed frames on the console instead:

```json
{
  "frames": [
    {
      "duration_ms": 250,
      "buttons": ["a", "dpad_up"],
      "left_trigger": 0.5,
      "left_stick": { "x": -1.0, "y": 1.0 }
    },
    {
      "duration_ms": 100,
      "buttons": []
    }
  ]
}
```

Stick values range from `-1.0` to `1.0`. Trigger values range from `0.0` to `1.0`. Frame durations range from 1 to 2,147,483,647 milliseconds. Button names use snake case XInput names such as `left_shoulder`, `dpad_up`, and `guide`.

## Building

_For in-depth info see [`DEVELOPING.md`](DEVELOPING.md)_.

[Buck2](https://buck2.build/) builds, tests and lints on every platform. You don't need to install it. Run `bin/buck2` (`bin\buck2.cmd` on Windows) wherever these docs say `buck2`, or add `bin` to your `PATH`. The first run downloads [DotSlash](https://dotslash-cli.com) and the Buck2 release that `toolchains/buck2` pins into `.tools`. Buck2 then downloads Rust, Python and every crate it needs.

You do need a few host tools:

- A C++ linker driver: GCC or Clang on Linux, the Xcode command line tools on macOS, or Visual Studio Build Tools with the C++ workload on Windows.
- `git` and `curl`.
- Python 3.11 or later for the `build_defs` scripts.
- rustup, only to build with Cargo.
- [reindeer](https://github.com/facebookincubator/reindeer), only to regenerate the build files after you change a `Cargo.toml`.

`./bootstrap.sh` (`bootstrap.ps1` on Windows) does the first-run setup by hand and lists any host tools it can't find.

The pinned [xenon-forge](https://github.com/landaire/xenon-forge) cell supplies the Xbox 360 target, XEX tools, and checksum-pinned custom PPC64-ILP32 Rust and LLVM toolchains for Linux x86_64, macOS arm64, and Windows x86_64. Console builds use `-m ppc64-ilp32`.

Nix users can install the complete host tool set with `nix profile install path:.#openxbdm-tools`, run one tool with `nix run path:.#xeedee -- ARGS`, or enter the development environment with `nix develop path:.`. The Nix and devenv shells consume the same definitions from `nix/development-environment.nix`.

The flake exposes `xeedee`, `xeedee-controller`, `openxbdm-kd`, `openxbdm-server`, and `openxbdm-ffi-bindgen` as individual packages and apps. Its default `openxbdm-tools` package contains all five.

| Command                                                                    | Purpose                                                                                        |
| -------------------------------------------------------------------------- | ---------------------------------------------------------------------------------------------- |
| `buck2 build //: //bindings/... //openxbdm/... //xbox360/...`              | Build everything: host crates, C++ headers, and the console module.                            |
| `buck2 test //: //bindings/... //openxbdm/... //xbox360/...`               | Run the unit, integration and documentation tests, and check the Rust release pin.             |
| `buck2 build //xbox360:openxbdm --show-output`                             | Build the console module, `openxbdm.xex`.                                                      |
| `buck2 build -m ppc64-ilp32 //xbox360:openxbdm-retail-dashlaunch --show-output` | Build the retail DashLaunch plugin, `openxbdm-retail-dashlaunch.xex`.                           |
| `buck2 run //openxbdm/cli:xeedee-bin -- ARGS`                              | Run `xeedee`.                                                                                  |
| `buck2 build //openxbdm/cli:xeedee-bin?release`                            | Build an optimized host binary with external debug information.                               |
| `buck2 build //openxbdm/cli:xeedee-bin?release_no_symbols`                 | Build an optimized host binary without symbols.                                                |
| `build_defs/lint.py`                                                    | Check formatting and clippy diagnostics.                                                       |
| `build_defs/lint.py --format`                                           | Format the workspace crates.                                                                   |
| `build_defs/package_release.py --version V --target T`                  | Archive the host tools and the FFI libraries.                                                  |
| `build_defs/package_module.py --version V`                              | Copy out the console module builds under release names.                                        |
| `build_defs/update_buck_files.py`                                       | Regenerate the build files after a change to a `Cargo.toml` or `Cargo.lock`.                   |
| `toolchains/update_rustfmt_release.py`                                  | Regenerate `toolchains/rustfmt_release.bzl` after a change to `RUSTFMT_NIGHTLY` in the script. |

## Tests

- `openxbdm/server/host/tests/<domain>.rs`: integration tests that start the host server and send every command over TCP, through `openxbdm-client` where it has the command and as raw lines otherwise. `framework.rs` covers dispatch and access rules, `trace.rs` the `verbose` trace texts, `network/` the `ipproxy`, `netcap`, and `netsim` engines; `common/` holds the shared harness.
- `openxbdm/client/tests/`: Insta snapshot tests of command encoding and reply parsing against captured fixtures.
- Unit tests in `openxbdm-core`, `openxbdm-client`, `openxbdm-cli`, and `openxbdm-server`.

`build_defs/update_buck_files.py` generates a Buck2 test target for each
unit test and `tests/*.rs` file.

## Other Documentation

- `DEVELOPING.md`: environment, build, third-party code, deployment, recovery, differential testing.
- `docs/re-notes/status.md`: component status.
- `docs/re-notes/parity.md`: per-command, export, and control code coverage; gaps and deviations.
- `docs/re-notes/xbdm.md`: protocol, command table, and feature map.
- `docs/re-notes/commands/`: command specifications (`framework.md`, `group1.md` to `group8.md`).
- `docs/re-notes/parity/`: per-domain parity records.
- `docs/re-notes/exports.md`: export table.
- `docs/re-notes/dispatcher.md`: debug monitor control dispatcher.
- `docs/re-notes/pgo.md`: PGO instrumentation runtime.
- `docs/re-notes/module-loading.md`: kernel module search and boot-time replacement.
- `docs/re-notes/kd.md`: kdnet protocol and the kernel debugger host.
- `docs/re-notes/nuances.md`: behaviors requiring exact compatibility.

## License

Dual-licensed under either of:

- [Apache License, Version 2.0](LICENSE-APACHE)
- [MIT license](LICENSE-MIT)

at your option.
