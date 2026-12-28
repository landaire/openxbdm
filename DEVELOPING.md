# Developing

## Overview

This repository builds two kinds of things:

- Host tools that run on your PC: the `xeedee` client, the `openxbdm-kd`
  kernel debugger host, and the FFI libraries.
- The console module, `openxbdm.xex`: our replacement for `xbdm.xex`, the
  debug monitor (XBDM) that a development kit normally loads from its
  flash at boot.

The console module comes in three builds. The development-kit builds differ in how they get onto the console and how they recover from a bad boot. The retail build replaces unavailable development-kit services and runs as a DashLaunch plugin.

| Build | Target | Use it when |
| --- | --- | --- |
| `openxbdm.xex` | `//xbox360:openxbdm` | You run `openxbdm-kd host` on your PC and it hands the module to the console at boot. Nothing is written to the console. |
| `openxbdm-boot-guard.xex` | `//xbox360:openxbdm-boot-guard` | You copy the module to `DEVKIT:\FlashEx\xbdm.xex` on the console's disk, with no PC involved at boot. |
| `openxbdm-retail-dashlaunch.xex` | `//xbox360:openxbdm-retail-dashlaunch` | You run a patched retail kernel with DashLaunch 3.21 on kernel 17559. |

Loading from the kd host is the safer method: if the module breaks, stop
the host and restart the console, and it boots the stock monitor again.

Copying to `DEVKIT:\FlashEx\xbdm.xex` makes the console load that file
instead of the stock monitor at every boot, for as long as the file
exists. If that module hangs or crashes during boot, the console hangs at
every boot, and without a running monitor you cannot delete the file over
the network. The boot guard exists to prevent that:

1. Every build of the module deletes `DEVKIT:\FlashEx\xbdm.xex` once its
   server has started, so a good boot runs openxbdm once and the next boot
   is back to the stock monitor.
2. The boot-guard build also checks for a marker file,
   `DEVKIT:\FlashEx\openxbdm.arm`, as the very first thing it does. You
   create the marker each time you install the module.
   - Marker there: the module deletes the marker and starts normally.
   - Marker gone: the marker was used up by an earlier boot, so that boot
     must have failed before it could delete `xbdm.xex`. The module does
     not start; it deletes `xbdm.xex` and restarts the console, which then
     boots the stock monitor.

So if a boot with openxbdm hangs, turn the console off and on: the second
boot finds no marker and puts the stock monitor back. This only fails if
the module crashes before its first instruction runs (for example, the
loader rejects the file); then use the kd host to serve a working module
for the same path, which deletes the file once it starts. Steps for both
methods: Console deployment, below.

## Environment

`toolchains/buck2` is a [DotSlash](https://dotslash-cli.com) file that
pins the Buck2 release: the URL, size and BLAKE3 digest of its build for
each host. `bin/buck2` (`bin\buck2.cmd` on Windows) runs that release
through DotSlash. It uses DotSlash from `PATH` when available; otherwise
`bootstrap.sh` (`bootstrap.ps1` on Windows) installs it into `.tools`,
which Git ignores. The first run fetches Buck2 into `.tools/dotslash`
and reports missing host tools.
Add `bin` to `PATH` to run it as `buck2`; the `build_defs` scripts use
`bin/buck2` unless `--buck2` names another executable. To run the
bootstrap script yourself on Windows, where PowerShell may refuse a
downloaded script:

    powershell -ExecutionPolicy Bypass -File bootstrap.ps1

To move to another Buck2 release, replace `toolchains/buck2` with the
`buck2` DotSlash file of that release:

    curl -fsSL -o toolchains/buck2 https://github.com/facebook/buck2/releases/download/<tag>/buck2

To move to another DotSlash release, change the version and SHA-256
values in both bootstrap scripts and run them again.

`devenv shell` and `nix develop path:.` use the shared definitions in
`nix/development-environment.nix`. They put `bin` on `PATH` and provide
the Rust release in `rust-toolchain.toml`, Reindeer, Python, Git, curl,
DotSlash, and the Linux native dependencies. The default standard
environment has no C compiler; the Linux shell includes Clang for the
small C shims in native dependencies. `devenv --profile ci shell` also
adds `bazel-remote` for the local CI action cache
(`ci/start-action-cache.sh`). Pushes and manual runs in CI use the shared
action cache of [build-cache](https://github.com/landaire/build-cache)
instead when the repository variables `TS_CLIENT_ID` and `TS_AUDIENCE`
are set. `mise.toml` puts `bin` on `PATH` for its tasks.

The flake locks its inputs in `flake.lock`. The default flake package
contains every host executable; each is also an individual package and
app.

Buck2 takes its Rust toolchain from the `xbox360` cell,
[xenon-forge](https://github.com/landaire/xenon-forge) at the commit in
`[external_cell_xbox360]` of `.buckconfig`, which Buck2 fetches with git.
The cell's `buck/rust_release.bzl` records the archives of one Rust
release: `rustc` (rustc, rustdoc, and the bundled lld), `rust-std`,
`clippy-preview` (clippy-driver), `llvm-tools-preview` (llvm-objdump), and
`rust-src`. Buck2 verifies each archive's SHA-256 and assembles the host
toolchain once, so `buck2 build` needs no installed Rust. Host code is
built only for the host Buck2 runs on.

`rust-toolchain.toml` names the same release for rustup and devenv, which
provide Cargo and rust-analyzer. `//:rust-toolchain-test` fails when the
two differ. To move to another release, update the cell (its
`buck/update_rust_release.py` and standard library overlay) and
`rust-toolchain.toml` together.

Formatting uses a nightly rustfmt, since `.rustfmt.toml` sets options that
only a nightly accepts. The `RUSTFMT_NIGHTLY` date in
`toolchains/update_rustfmt_release.py` pins it, and
`toolchains/rustfmt_release.bzl` records its `rustc` and `rustfmt-preview`
archives. After a change to the date, run

    toolchains/update_rustfmt_release.py

which writes `toolchains/rustfmt_release.bzl` from the nightly's channel
manifest on static.rust-lang.org. `--check` verifies, without network
access, that the file matches the date.

`toolchains/BUCK` declares the toolchains through `xbox360_toolchains()`
of the cell, with this project's flags: the release profile for host
crates, separate processes for doctests, and the size settings of the
console module.

Buck2 downloads everything it builds with except the host's linker
driver: `c++` (GCC or Clang) with the lld bundled in `rustc` on Linux,
Xcode command line tools on macOS, and MSVC build tools with a Windows SDK
on Windows. These stay host tools: the macOS and Windows SDKs cannot be
redistributed, and host executables link against the C library of the
system they run on. Console executables are linked by the bundled
rust-lld alone. The prelude's Python tools run on a CPython that Buck2
downloads; Python on the host is only for the `build_defs` scripts. Buck2
fetches the `xbox360` cell with `git`, and DotSlash downloads with `curl`.

Windows needs long paths enabled (`LongPathsEnabled` under
`HKLM:\SYSTEM\CurrentControlSet\Control\FileSystem`), since `buck-out`
paths exceed 260 characters, and `link.exe` still fails under a long
checkout path; CI copies the checkout to `C:\a`
(`ci/prepare-windows-runner.ps1`).

### Local changes to xenon-forge

To build against a xenon-forge working copy instead of the pinned commit,
place the working copy at `xenon-forge/` in this repository (the path of
the cell in `.buckconfig`; Git ignores it) and make the cell an
ordinary cell in `.buckconfig.local`:

    [external_cells]
      xbox360 = disabled

Buck2 does not follow a symbolic link out of the repository, so the
working copy must be a directory: a clone, a `git worktree`, or a jj
workspace of an existing checkout, for example

    jj -R ../openxbox/xenon-forge workspace add --name xeedee xenon-forge

Buck2 then builds from the working copy as it changes. To pin a new
commit, push it to GitHub, set `commit_hash` in `.buckconfig`, and remove
the `.buckconfig.local` entry.

## Build and test

Buck2 builds and tests the complete workspace:

    buck2 build //: //bindings/... //openxbdm/... //xbox360/...
    buck2 test //: //bindings/... //openxbdm/... //xbox360/...
    build_defs/lint.py

Cargo remains available for rust-analyzer and dependency maintenance, but
is not a build or release path.

`//third-party/rust` is not built as a whole: its rules for other hosts
are incompatible with this one.

The `smb` feature of `openxbdm-server`, `openxbdm-server-host`, and
`openxbdm-server-xbox360` is on by default. The platform crates depend on
`openxbdm-server` without its default features, then enable `smb` through
their own feature sets.

Build modes are configuration modifiers. `?dev` is the default and keeps external debug information. For host builds, `?release` adds `-Copt-level=3` to every crate and thin LTO to binaries and tests while keeping external debug information. `?release_no_symbols` makes the same optimized host build without symbols. Console modules keep their size optimization and LTO settings; the modes select whether they retain symbols. For example:

Console CI and releases select `-m ppc64-ilp32`, which uses xenon-forge's checksum-pinned custom PPC64-ILP32 Rust and LLVM toolchain for the current host.

    buck2 build //openxbdm/cli:xeedee-bin?release

On Linux, a host binary's external debug file is its `[symbols]` subtarget. The console module's `[elf]` subtarget is its external debugger image.

The target constraint is `//config:target`, with `[host]` and `[xbox]` values. Xbox module rules apply `[xbox]` and the required standard library configuration through their transition.

`build_defs/package_release.py` builds every release artifact with
`?release`. It archives the released executables (`xeedee`,
`openxbdm-kd`, and `xeedee-controller`) as
`xeedee-<version>-<target>`. GPUI normally emits its Windows shaders only
when its build script is compiled in release mode. Buck execution
dependencies intentionally use a separate development configuration, so
the Reindeer overlay in
`third-party/rust/fixups/gpui-pre-windows/overlay` makes that build script
emit the shaders on every Windows Buck build. The script archives the
`openxbdm-ffi` shared and static libraries (the `[cdylib]` and
`[staticlib]` subtargets of its library) with their C++ headers
(`//bindings:cpp`, written by `openxbdm-ffi-bindgen`) as
`xeedee-ffi-<version>-<target>`. The Buck profile gives only host binaries
and tests `-Clto=thin`, so the FFI libraries are built without LTO.

`build_defs/package_module.py` copies out the console module builds.
`.github/workflows/release.yml` publishes a release for a `vX.Y.Z` tag
that names the workspace version. `.github/workflows/nightly.yml`
publishes an immutable `nightly-<commit>` pre-release when the default
branch commit has not been published already. `build_defs/release_notes.py`
writes the notes of both.

## Xbox 360 module

`openxbdm-server-xbox360` targets `powerpc-unknown-xbox360`. Its
`[package.metadata.buck2.xbox360]` table names the default linker script
and the feature-specific boot-guard and retail variants.
`build_defs/update_buck_files.py` makes each binary an
`xbox360_executable` of the xenon-forge cell
(`@xbox360//buck:xex.bzl`). That rule configures itself and its
dependencies for the console, with the `core`, `alloc` and
`compiler_builtins` crates that the cell builds from the standard library
overlay. `xbox360/BUCK` builds the module from it with the cell's
`xex_from_assembly`:

| Target | Module |
| --- | --- |
| `//xbox360:openxbdm` | `openxbdm.xex`, for the kd host |
| `//xbox360:openxbdm-boot-guard` | `openxbdm-boot-guard.xex`, with the `boot-guard` feature, for `DEVKIT:\FlashEx` |
| `//xbox360:openxbdm-retail-dashlaunch` | `openxbdm-retail-dashlaunch.xex`, with the `retail-dashlaunch` feature, for DashLaunch |
| `//xbox360:openxbdm-no-rewrite` | `openxbdm-no-rewrite.xex`, without the save and restore rewrite |

The module declares its kernel and XAM imports through `xbox360-sys` and
uses the `xbox360` crate (both from crates.io) for spin locks, module and
export lookup, the time base, system time, tick count, sleeps, last-error
values, the kernel version and the hardware flags. `src/kernel.rs` keeps
the helpers whose stock behaviour the `xbox360` crate does not have:
events and critical sections initialized in place, `DbgPrint` with the
message as its argument, the 64-bit performance frequency, the base
kernel version read without the unresolved-import check, and the write
of the hardware flags and read of the boot flags.
`openxbdm-core` takes `NtStatus`, `KernelError`, `Win32Error` and
`Hresult` from `xbox360_sys::status`, which builds on every host; the
monitor's result codes and reply texts are its `XbdmHresult` trait,
`xbdm_success`, `xbdm_error` and `ErrorCode::hresult`.

Each import record is in a section `.xthunks.<path>` and each data
import slot in a section `.xvars.<path>`, so `--gc-sections` removes the
ones nothing uses. The linker script generated from the XEX manifest
collects them with `*(.xthunks .xthunks.*)` and
`*(.xvars .xvars.*)`.

Console crates are built for size (`toolchains/BUCK`): `-Copt-level=z`,
one code generation unit, and `-Cpanic=immediate-abort`.
`xbox360_executable` compiles the executable as one fat LTO code
generation unit, and rustc writes that unit as assembly along with the
image it links (the `[asm]` subtarget and the default output of the
executable).

The cell's `xbox360-asm-rewrite` replaces the callee-saved register saves
and restores in prologues and epilogues with shared helper routines.
rustc assembles the result, and rust-lld links it with
`compiler_builtins` as rustc links the executable. The build fails unless
the same link of rustc's own object reproduces rustc's image. An audit of
the disassembly fails it if any rewritable sequence remains. The module
targets have subtargets for the intermediate files: `[asm]`, `[elf]` (the
image with symbols and debug information), `[disassembly]`, `[audit]`,
`[rewrite-report]`, `[refusals]` (each sequence left unchanged and why),
`[reservations]`, and `[gdb]` and `[lldb]` (debugger command files that
load `[elf]` and the standard library source).

In every case the build fails if the image holds an `lwarx`, `ldarx`,
`stwcx.`, or `stdcx.` outside the interrupt-protected form the kernel
loader accepts. LLVM emits unprotected reservations for
`core::sync::atomic` read-modify-write operations unless `core` carries
the atomics overlay of xenon-forge (`toolchain/rust-std-xbox360`), as the
cell's `core` does.

xex-link (`xbox360//crates/xex-link:xex-link`) converts each image with
the matching development or retail manifest under `xbox360/`.

## Console deployment

### Kernel debugger host

The recommended method writes nothing to the console disk. While a kd
host is attached, the kernel requests each module from the host before
its own devices, so `openxbdm-kd host` can supply openxbdm at boot.
Stopping the host and rebooting returns the console to stock XBDM from
flash.

kdnet setup, once, through stock XBDM (the address and port are stored in
flash):

    xeedee -H <console> kdnet set IP=<host> Port=50000
    xeedee -H <console> kdnet enable
    xeedee -H <console> reboot

The host must reach the kdnet target address on the local link. For an
APIPA target address (169.254.x.y) add a host route, for example

    nmcli device modify eth0 +ipv4.routes 169.254.59.14/32

Development loop:

1. `buck2 build //xbox360:openxbdm --show-output` (no `boot-guard`
   needed).
2. Start the host and reboot the console:

       openxbdm-kd host --file "host:\Device\Harddisk0\Partition1\DEVKIT\FlashEx\xbdm.xex=$(buck2 build //xbox360:openxbdm --show-simple-output)"

3. Test against port 730. To return to stock XBDM, stop the host and
   reboot.

Kernel debugger notes: `docs/re-notes/kd.md`. Do not set breakpoints in
the kd poll path (`0x801b4990`); do not single step with MSR.SE on
hardware (bug check 0x2b).

### FlashEx file

Use only the boot-guard build here (Overview, above, explains why):

1. Build `//xbox360:openxbdm-boot-guard`.
2. Copy it to `DEVKIT:\FlashEx\xbdm.xex`.
3. Copy any file to `DEVKIT:\FlashEx\openxbdm.arm` (the marker).
4. Turn the console off and on.

For example:

    xeedee -H <console> file put "$(buck2 build //xbox360:openxbdm-boot-guard --show-simple-output)" 'DEVKIT:\FlashEx\xbdm.xex'
    xeedee -H <console> file put openxbdm.arm 'DEVKIT:\FlashEx\openxbdm.arm'

What happens at boot:

- Marker present: the module deletes the marker and starts. Its server
  thread deletes `DEVKIT:\FlashEx\xbdm.xex` (up to 30 attempts, one
  second apart, while the disk comes up) before it accepts connections,
  so the next boot loads the stock monitor from flash.
- Marker absent: an earlier boot used the marker but never got far enough
  to delete `xbdm.xex`. The module starts nothing, deletes `xbdm.xex`, and
  restarts the console into the stock monitor. If the deletion fails, the
  console runs on without any debug monitor.

If the boot hangs, turn the console off and on; the next boot restores
the stock monitor. If the module never starts at all (it fails before its
entry point), or you installed a build without the boot guard, start
`openxbdm-kd host --file` serving a working module for the same path and
restart the console; that module deletes the file once its server starts.
Each installation covers one boot; repeat steps 2 to 4 for the next one.

### Retail DashLaunch plugin

Build the retail plugin with the custom PPC64-ILP32 toolchain:

    buck2 build -m ppc64-ilp32 //xbox360:openxbdm-retail-dashlaunch --show-output

Configure DashLaunch to load the resulting `openxbdm-retail-dashlaunch.xex` as a plugin. Do not replace a retail system file with this image. The retail kernel must already permit direct kernel memory writes.

The current implementation is verified only on retail kernel 17559 with DashLaunch 3.21. Startup rejects unknown kernel offsets and unknown DashLaunch data layouts. See `docs/re-notes/retail-dashlaunch.md` for the reconstructed boundaries and unsupported devkit services.

## Differential testing

`xeedee parity record` sends each line of a command list to a monitor
and writes every reply (head, body lines, binary length and digest) as
JSON; `xeedee parity compare` compares two recordings and exits with
status 1 when they differ outside the varying fields. Run the list once
against stock XBDM (kd host stopped) and once against openxbdm (served by
the kd host), each starting without `DEVKIT:\oxtest`:

    xeedee -H <console> parity record \
        --commands docs/re-notes/parity/hardware-commands.txt --output stock.json
    xeedee -H <console> parity record \
        --commands docs/re-notes/parity/hardware-commands.txt --output openxbdm.json
    xeedee parity compare \
        --variances docs/re-notes/parity/hardware-variances.txt stock.json openxbdm.json

The list holds only lines that are safe to repeat; excluded commands and
the varying fields are described in `docs/re-notes/parity/hardware.md`.

## Buck rules

The build files of the crates follow the Cargo manifests. Do not edit
them; after a change to a `Cargo.toml` or `Cargo.lock`, run

    build_defs/update_buck_files.py

which writes:

- `third-party/rust/BUCK`, through `reindeer buckify`: the rules for the
  crates.io and git dependencies, each limited to the hosts that use it
  (`build_defs/third_party.bzl`).
- `openxbdm/**/BUCK`: the rules for each workspace crate. A library becomes
  `:<lib>`, a binary `:<bin>-bin`, their unit tests `:<lib>-lib-test` and
  `:<bin>-bin-test`, the integration test `tests/<name>.rs`
  `:<name>-test`, and an example `:<name>-example`. A crate whose
  resolution changes with `--all-features` also gets its library and
  binaries with `-all-features` after the target name. A library with the
  `cdylib` crate type gets Cargo's shared library name.

A crate built for the Xbox 360 has a `[package.metadata.buck2.xbox360]`
table that names its module kind (`kind`: `title`, `title-dll` or
`system-module`) and its XEX manifest (`manifest`). It may have only binaries,
which become `xbox360_executable` rules (`@xbox360//buck:xex.bzl`)
without tests. The rule derives its linker script from the manifest.
Build scripts of workspace crates are not supported.

The other build files are written by hand: `BUCK` (the Rust release
check), `bindings/BUCK` (the C++ headers), `xbox360/BUCK` (the console
module), `build_defs/BUCK`, `platforms/BUCK` and `toolchains/BUCK`.

Test-only and optional third-party dependencies, and third-party features
that only `--all-features` enables, are normal dependencies of
`third-party/rust/Cargo.toml`; the script names any that are missing.

Tests run from the project root with `CARGO_MANIFEST_DIR` set to the
crate directory, relative to that root. Read fixtures through
`std::env::var_os("CARGO_MANIFEST_DIR")` at run time, not `env!`.

`build_defs/rust_test.bzl` adds `InternalRunnerTestInfo` to the prelude's
`ExternalRunnerTestInfo`. `buck2 test` lists each binary's libtest cases
(`--list --format terse`), runs every case in its own process
(`--exact <name>`), and reports pass, failure (with the case's output),
or skip (`#[ignore]`) per case. That needs buck2 2026-10-01 or later.

`build_defs/lint.py` checks formatting with the pinned nightly rustfmt
(`.rustfmt.toml`) and the clippy diagnostics of every host target;
`build_defs/lint.py --format` formats the sources. Console executables
have no clippy subtarget.

The test harness layout follows the rarchive repository (`../rarchive`).

## Third-party code

Dependencies are not vendored. Cargo fetches them from crates.io, and
Buck2 downloads each crate from crates.io and checks it against the
SHA-256 in `Cargo.lock`. The crates of
[acceleration](https://github.com/landaire/acceleration), which are not on
crates.io, are a git dependency pinned to one commit; Buck2 fetches that
commit with `git` (a `git_fetch` rule). The xbox360 cell builds the
console's standard library crates from the Rust release's `rust-src`
archive with its overlay; it pins their crates.io dependencies by SHA-256
the same way.

To add or update a dependency:

1. Edit the workspace `Cargo.toml` and the crate manifests.
2. Run `build_defs/update_buck_files.py`.
3. Add fixups under `third-party/rust/fixups/<crate>/fixups.toml` for
   build scripts and files that sources include at compile time.

## Kernel debugger crates

`openxbdm-kd-core` is the `no_std` codec and packet session for kdnet;
`openxbdm-kd` holds the UDP transport, client, GDB target and the
`openxbdm-kd` binary. Protocol notes are in `docs/re-notes/kd.md`. The codec
snapshot tests decode `openxbdm/kd/core/tests/fixtures/kd.log`
(`time peer length hex` lines, the format written by
`openxbdm-kd listen --log-file`). Append new captures there and review the
snapshots with `cargo insta review`. `tests/fixtures/file_io.log` holds the
host file requests of one `xbdm.xex` load, captured with
`openxbdm-kd host --file ... --log-file`.

`xeedee kdnet show` prints the kdnet record in flash;
`xeedee kdnet set --ip <host> --port 50000 [--mac AA-BB-CC-DD-EE-FF]`,
`kdnet enable` and `kdnet disable` write it.

Live checks need kdnet enabled and nothing else bound to UDP 50000. Boot
with XBDM served from the host, then check XBDM on port 730 and the
`file close ...: 258048 bytes served` line:

    openxbdm-kd host --file 'host:\Device\Flash\xbdm.xex=xbdm.xex'

GDB:

    openxbdm-kd gdbserver
    gdb -batch -ex 'set endian big' \
        -ex 'target remote 127.0.0.1:2159' -ex 'info registers pc' \
        -ex 'x/2c 0x80040000' -ex detach
