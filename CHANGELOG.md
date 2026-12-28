# Changelog

## Unreleased

### Server engine

- Add `openxbdm-server`, a `no_std`, allocation-free command engine with the stock dispatch rules (access masks, development-kit-only and own-thread flags, dedicated connections), continuations for 202/203/204 transfers, notification channels, command processors, and the settings file.
- Implement all 177 stock XBDM 2.0.21256.0 commands in eleven domains (session, security, console, system, file system, memory, debugger, network, performance, hardware, services) over per-domain backend traits.
- Move the protocol grammar, status codes, and authentication function shared by client and server into `openxbdm-core`.
- `openxbdm-core` takes `NtStatus`, `KernelError`, `Win32Error` and `Hresult` from `xbox360-sys`; the monitor's result codes and default reply texts are the `XbdmHresult` trait, `xbdm_success`, `xbdm_error` and `ErrorCode::hresult`.
- Keep status integers at the wire and the kernel/title ABI: handlers and continuations return `Result<Reply, CommandError>`, converted to the reply line's result in `send_status`; backend traits fail with `KernelError` (a kernel status with named variants and exact passthrough of others) or per-domain error enums; exports, control codes, and reply texts that print a code convert typed errors at that point. `ErrorCode` is an enum of the result-table codes, and `Win32Error` carries Win32 codes.
- Add the `smb` feature (default): every drive whose device exists, from the drive table and the internal drive mapping, is an SMB share served through `smb2-server`, with share identifiers common to all connections; logons need no password while security is off; while the console is locked, logons, opens, renames, and deletes fail. Optical drives and read-only volumes are read-only shares, and volume information comes from FileFsAttributeInformation. Change notifications report changes made by titles and XBDM through a scan of the watched directory every 2 seconds. Connections close without a logon after 30 seconds, when stalled for 30 seconds, and when idle without open files for 15 minutes; a full table replaces the oldest connection without a session, or else the one silent longest if silent for 5 minutes; a logon naming a previous session ends that session. File reads take a byte slice or a pool range (`ReadTarget`).
- Backend trait methods that access memory by address are `unsafe fn` with stated contracts, and pool, device and RPC handles can only be made by the backend. `openxbdm-server` denies unsafe code except in the modules that call those methods.

### SMB server

- Add `smb2-server`, a `no_std`, allocation-free, sans-io SMB 2 and SMB 3 file server: dialects 2.0.2, 2.1, 3.0, 3.0.2, and 3.1.1 (also from an SMB 1 multi-protocol negotiate) with 3.1.1 negotiate contexts, preauthentication integrity, and FSCTL_VALIDATE_NEGOTIATE_INFO; compound requests; NTLMv2 logons in SPNEGO or raw NTLMSSP; HMAC-SHA256, AES-CMAC, and AES-GMAC signing; AES-128-CCM and AES-128-GCM encryption; byte-range locks and change notification kept across a server's connections, with asynchronous replies and CANCEL; NT wildcard directory queries; file, file system and security information; and share enumeration through the `srvsvc` pipe. Failures are typed (`FsError` from backends, `AuthError`, `PipeError`, `PathError`) and become NT statuses only in replies.

### Host server

- Add `openxbdm-server-host`: the engine over std TCP sockets with one simulated console shared by all connections, and UDP name discovery.
- Add integration tests per domain that send every command to the host server over TCP.
- Run on Windows (writability through `WSAPoll`) and macOS, where a socket is reported writable only with a full transfer block of send space free, so a stalled reader does not block other connections.
- Serve SMB on `--smb-listen` (default `127.0.0.1:1445`) over the simulated volumes.
- Simulate XAM's media verification service for the `civ*` commands (session states, injected errors, and timed passes over an empty drive on a settable millisecond clock) and XAM's feature switch for `feature` (stored mask and DbgPrint texts); the `httpreg` request carries the `Connection: Close` and `Host` lines XAM writes and follows redirects as XAM does.

### Xbox 360 module

- Add console backends for every domain, the debug monitor control dispatcher (all 103 stock handler codes), and all 253 stock exports through `export!`/`export_raw!` and xex-link.
- Run server services inline under a startup lock until the command loop starts, so exports called during boot do not wait for the server thread.
- Threads wait for the server thread only while it runs its pass loop: debug events, thread notifications, and queued services take their default disposition before the first pass and after the loop stops, and thread notifications are posted without waiting unless the thread may stop.
- Enter the module entry point, the kernel debug routine, the thread notification, the control dispatcher, and the remaining kernel callbacks through the export bridge, and call console routines through frames that reserve the console argument area.
- Create the server thread with stock's flags, which make it not debuggable, and stock's 0x8000-byte stack: the server state is a static built at compile time, and the service loop keeps socket event handlers, continuations, and startup work in frames of their own.
- Build with `-Cpanic=immediate-abort`, and write text replies of every capacity through one non-generic writer.
- Add the `boot-guard` feature: a boot without `DEVKIT:\FlashEx\openxbdm.arm` removes the `DEVKIT:\FlashEx\xbdm.xex` override and restarts into the flash monitor.
- Add `openxbdm-retail-dashlaunch.xex` for patched retail kernels running DashLaunch. The normal `openxbdm.xex` remains for development kernels. The port of tuxuser's kernel 17559 and DashLaunch 3.21 work replaces devkit executable mappings with verified retail paths, selects SystemApp networking, reconstructs monitor registration, processor state, memory statistics, and CD-ROM channel discovery, and keeps absent devkit hooks optional. The XEX is keyed and signed with the development key.
- Deploy the module as `DEVKIT:\FlashEx\xbdm.xex` with a matching bounding path; it removes that file at startup.
- Pack the image on 4 KB pages (`.text` at `0x91f01000`; xex-link derives section alignment from the small-pages flag), so the image ends below xshell at `0x92000000`.
- Replace inline callee-saved register saves and restores with shared helpers (`xbox360-asm-rewrite` of xenon-forge on the module's LTO assembly; `//xbox360:openxbdm-no-rewrite` builds without it), and fail the build on reservation instructions the kernel loader reports as unprotected.
- Shrink static data to stock's layouts: 0x298-class connection slots, 0x488-byte breakpoint blocks taken from the pool as stock does (a set fails only when the pool is exhausted), a static transfer block with pool fallback for `threads`, `getcontext`, and similar replies, and detour records from the pool at the first `detour start`.
- Keep the breakpoint table under a spin lock taken at IRQL 0x7c, as stock does, so that exceptions dispatched in place (above passive level, on the server thread, after a stack overflow, or nested in a waiting thread) step over table breakpoints, report them without a stop, and remove an unloaded module's breakpoints. Breakpoints stop only threads that can stop; `break now` ends unresolved on the command thread as in stock. A stack overflow marks the thread so its later exceptions end unresolved.
- Wake the server thread through a self-addressed datagram when a thread posts a debug event, so the event is taken at once rather than at the next 20 ms pass; without delivery the 20 ms pass remains.
- Run `civinject`, `civstart`, `civstop` and `civverify` (dispatch flag 0x4) on a new title-process thread that the server thread waits for, as stock does, so XAM's media verification uses the title's handles; meanwhile an exception that stops its thread still waits for the server, and other posts that would wait take their non-waiting path.
- Exports that translate drive paths (PGO export 107, the optical disc log, captures, traces) copy the drive table the server publishes and translate on the caller's thread, so they work wherever stock's do.
- Loaded footprint: image 0xbb000 bytes (stock 0xaf000); with xshell idle the console reports 22 more free pages than with stock XBDM.
- Place the export table in an executable section (`.xexp`); the loader hypercall reads it only from protected code pages.
- `threads` reads the process objects at debug monitor data +0x50 and +0x54; the listener sets SO_REUSEADDR before bind; `getmemex` missing texts are `missing ADDR` and `missing LENGTH`.
- Boots on a devkit in place of stock XBDM; xshell loads against its exports.
- Declare kernel and XAM imports through `xbox360-sys`, and use the `xbox360` crate for spin locks, module and export lookup, the time base, system time, tick count, sleeps, last-error values, the kernel version and the hardware flags. Import records and data import slots are in per-import `.xthunks.*` and `.xvars.*` sections, so the XEX imports only what the module calls.
- The counter sampler timer (stock 0x91f2b110) and the network simulator timer (stock 0x91f8ed88 region) are initialized with `KeInitializeTimerEx` process type 2 (`ProcessType::SYSTEM`), the `li r5,2` of both stock call sites.
- Kernel BOOLEAN results (`MmIsAddressValid`, `HalIsExecutingPowerDownDpc`, `RtlTryEnterCriticalSection`) are tested on their low byte.
- `xconfig` writes fail with `InvalidParameter` for values above 0xffff bytes, the largest size `ExSetXConfigSetting` takes.
- Data breakpoints write DABR with a zero upper word.
- Serve SMB on TCP port 445 from the server thread's select loop, with two connections of two 0x10400-byte pool buffers each; without the port the monitor runs without SMB.
- Flash updates fail with `InvalidParameter` when the image header points outside the uploaded image, where stock reads past the buffer.
- The module does not load when the loader leaves a kernel data import unresolved (as Xenia does for some), so later reads need no check.
- PIX stream writes and reads use the stream's file handle; the handle address added the session address twice.
- Register the thread notification with a 16-byte record; the kernel writes its list link at +0xC, past the 12 bytes registered before.
- `rpc` uploads stop at the end of the call buffer, `rpc` creation and xhttpproxy certificate sizes fail on overflow, and XEX header field reads stop at the field's size, where stock overruns memory.

### Kernel debugger

- Add `openxbdm-kd host`: acts as the console's debugger host, serves the kernel's host file requests from `--file` mappings (for example XBDM from a local image), and keeps an image's load-symbols stop (`--stop-on-load`) so memory can be patched before its entry point runs.
- The host file service fails with `HostFileError`, converted to the FILE_IO reply status.
- `openxbdm-kd host` serves every kernel that the console starts, after a shadow boot, a reboot, a crash with its dump, or a loss of power, also at another network address. It follows the console to an address with the same hardware address on the local network and reports kernels that it does not serve. It stays at an address given with `--target` or `OPENXBDM_KD_TARGET`. kdnet has no authentication: any machine on the network can pass for the console and read the files given with `--file`.
- `openxbdm-kd` prints a line that begins with `WARNING` when no kernel reports within 20 s after the last one ended, or when it hears a kernel only after its start. Such a kernel uses the files of the console and not those given with `--file`.
- `openxbdm-kd` answers the kernel's beacons, so that a kernel that stopped reporting to the host reports again.
- `openxbdm-kd` no longer ends with an error when an acknowledgement is lost, and does not handle a stop twice that the kernel repeats after a reset.
- Serving `DEVKIT\FlashEx\xbdm.xex` from the host boots openxbdm without writing the console disk; stopping the host and rebooting returns to stock XBDM.
- `openxbdm-kd gdbserver` shows every processor as a thread (reading another processor's registers switches the kernel to it), forwards debug output and module loads to the debugger console, holds the console at an image load with `--stop-on-load`, and makes the kernel report to the host as soon as it starts. `--registers 32` describes the low words of the registers as 32-bit PowerPC (`powerpc:common`) for titles compiled as 32-bit code, so GDB loads their ELF and both debuggers unwind their frames; the default `64` describes the registers as they are. A trap that another processor reaches at a step target is reported for that processor, not as the end of the step.
- `openxbdm-kd gdbserver` answers GDB once when the console takes longer than 2 s to stop. GDB no longer ends with `Remote replied unexpectedly to 'vMustReplyEmpty'`.
- `openxbdm-kd gdbserver` supports one hardware watchpoint (`watch`, `rwatch`, `awatch`) within an aligned doubleword. A step runs a branch without leaving the stop. Another processor that runs into a step breakpoint is moved on without a stop, and with `set scheduler-locking step` the other processors pass the debugger's breakpoints.
- Add `openxbdm-kd gdbserver --stop-on-connect` to hold the safe attachment stop while the debugger connects.
- Let `openxbdm-kd gdbserver --gdb-command FILE` launch GDB automatically after the listener and target stop are ready, with the selected PowerPC register architecture and big-endian byte order; GDB uses the host process's standard streams for one-command trace capture.
- Add `openxbdm-kd function-trace`: install raw entry traps from an address/name file, record repeated entries or first-entry coverage through `--once`, optionally reboot before tracing with `--reboot-first`, reject the breakpoint exception dispatch path, stop at a selected image load, and restore every instruction on completion or Ctrl-C.
- `KdClient::switch_processor` and `Request::SwitchProcessor` (0x3150): the kernel makes the named processor serve requests and that processor reports its stop.

### Client

- `xeedee -H NAME` looks the name up as a console name when DNS does not know it.
- `xeedee screenshot` decodes 10-bit front buffers (`A2R10G10B10`, `X2R10G10B10`), the linear `A8R8G8B8`/`X8R8G8B8` forms, and YCbCr color spaces. `PixelFormat` names the reported `D3DFORMAT`, `ScreenshotMetadata::colorspace` is a `ColorSpace`, and the FFI `is_linear_xrgb8888` is `is_decodable`.
- Match stock replies in the client: debugger commands (`isbreak`, `isstopped`, `stopon`/`nostopon`, `continue`, `dbgextld`; no `execute` data breakpoint), `consoletype`, `consolemem`, `getnetaddrs`, `setmem` partial writes, `getmem` lengths, file transfer ranges and `fileeof` dispositions, `screenshot` detiling, and discovery name matching.
- Add client commands for `getcontext`, `setcontext`, `isdebugger`, `debugger`, `kd`, `kdlite`, `kdnet`, `threadstat`, `crashdump`, `break now`, lock mode, users, privileges, `authuser`, `adminpw`, and `keyxchg`.
- Add `xeedee parity record` and `xeedee parity compare`: record the replies to a command list and compare two recordings outside listed varying fields.
- Report 4xx replies outside the result table as remote errors with their code (`RemoteStatus`); parse stop exception codes as `NtStatus`, thread last errors as `Win32Error`, and the PIX capture file result as a hexadecimal HRESULT, failing on malformed text.
- Compute the key exchange in the group stock XBDM uses on the console, for both the client and the server: the group table reaches the kernel without the byte swap that client values get, so the generator is 2^761 and each modulus qword is byte reversed in wire layout. A session key from `keyxchg` matches stock XBDM's, so `adminpw passwd=` and `authuser passwd=` store the intended passwords.
- The command-line client is `xeedee`.
- Add typed `autoinput` client commands for virtual controller binding, fixed packets, timed packet queues, and queue status.
- Add the GPUI Kit `xeedee-controller` application for relaying a connected host controller or a JSON controller script to a console.
- Use the macOS Game Controller framework so connected controllers report live button, trigger, and stick input.
- Add the `GetHddBlock` client command (`gethddblk`) and `openxbdm_client::disk`: `RemoteDisk` reads a console block device as an `fskit::AsyncReadAt` source in 128 KiB sector runs, up to 64 MiB per read, `Client::discover_device_size` finds a device's size from its `400` replies, and `Pull` drives a resumable whole-device copy.
- Add `xeedee disk devices`, `xeedee disk read`, and `xeedee disk pull`: list and probe block devices, read bytes of one, or copy one to an image file that `--resume` continues from its `.progress` file. They only read. `devices` probes only hard disk and memory unit storage unless you name a device, since `gethddblk` on `\Device\Flash` stopped kernel 16547.
- Add `xeedee disk partitions` and `xeedee disk fatx`: print a device's partition layout, or list, extract, scan, recover from, and describe the FATX volumes of a device in place, through the read-only commands of [acceleration](https://github.com/landaire/acceleration)'s `fatxtool`. The `fatxtool` commands that write are not available.

### Build

- Build, test and lint with Buck2. `build_defs/update_buck_files.py` generates `openxbdm/**/BUCK` for each workspace crate from Cargo's resolution, including test targets and `-all-features` variants, and `third-party/rust/BUCK` through Reindeer.
- Organize workspace crates by component under `openxbdm/`, including `cli`, `client`, `controller`, `ffi`, `kd`, and `server`, with nested packages for component-specific support crates.
- Restrict generated openxbdm targets to the openxbdm, bindings, and Xbox module package trees with an enforced Buck2 package visibility boundary.
- Provide a Nix flake with packages and apps for every host executable, an aggregate `openxbdm-tools` package, and a development shell that shares its packages and environment with `devenv.nix`.
- Buck2 downloads each crates.io dependency and checks it against the SHA-256 in `Cargo.lock`; nothing is vendored. Cargo fetches from crates.io.
- Build the Xbox 360 module with Buck2 (`//xbox360:openxbdm`, `//xbox360:openxbdm-boot-guard`) on every host, with the toolchain, standard library overlay, build rules, xex-link and xbox360-asm-rewrite of xenon-forge as the `xbox360` external cell pinned to a commit. rustc assembles the rewritten module, and llvm-objdump comes from the Rust release; no LLVM installation, overlay step or `build_xbox360.sh` is needed.
- Update xenon-forge and its Rust bootstrap pin. CI and release module builds use checksum-pinned prebuilt PPC64-ILP32 Rust and custom LLVM toolchains on Linux x86_64, macOS arm64, and Windows x86_64.
- The module's `[elf]` keeps its symbols and debug information, which the XEX leaves out, and `[gdb]` and `[lldb]` load it into a debugger with the standard library source (xenon-forge with debug information).
- Buck2 uses the Rust release that the `xbox360` cell pins (1.98.0); `rust-toolchain.toml` names the same release for Cargo and rust-analyzer, and `//:rust-toolchain-test` checks that they match. On Linux the host C driver links with the lld bundled in `rustc`.
- Generate the C++ headers of `openxbdm-ffi` with Buck2 (`//bindings:cpp`, through `openxbdm-ffi-bindgen`), and build its shared and static libraries as subtargets of its library.
- Format with a pinned nightly rustfmt (`.rustfmt.toml`); `build_defs/lint.py` checks formatting and clippy diagnostics through Buck2.
- `?dev`, `?release` and `?release_no_symbols` select development, optimized and symbol-free optimized configurations. Development and release host binaries keep debug information in an external symbol file.
- Report each libtest case as its own Buck2 test through the internal test runner.
- `bin/buck2` (`bin\buck2.cmd` on Windows) runs the Buck2 release that the DotSlash file `toolchains/buck2` pins, through a DotSlash that `bootstrap.sh` or `bootstrap.ps1` installs into `.tools` on first use, so no Buck2 installation or Nix is needed. The bootstrap scripts report missing host tools (the C++ linker driver and SDK, git, long paths on Windows). The `build_defs` scripts, `devenv.nix`, `mise.toml` and CI use the wrapper; `devenv.nix` provides no C compiler or LLVM tools.
- The devenv shell resolves `CARGO_HOME` through symbolic links, so Cargo builds of `openxbdm-ffi-bindgen` work when the home directory is a link (Fedora Atomic).
- CI builds and tests everything, including the console module and the C++ headers, with Buck2 on Linux x86_64, macOS arm64 and Windows x86_64, and checks formatting, clippy diagnostics and the generated files on Linux x86_64. Pushes and manual runs read and write the shared action cache of [build-cache](https://github.com/landaire/build-cache) on every platform, with action keys that name the runner image and the devenv definition; other runs use a bazel-remote action cache on Linux and macOS.

### Releases

- A `vX.Y.Z` tag that names the workspace version publishes the console module (`openxbdm-<version>.xex` and `openxbdm-boot-guard-<version>.xex`), and for Linux x86_64, macOS arm64 and Windows x86_64 the `xeedee`, `openxbdm-kd`, and `xeedee-controller` executables and the FFI libraries with C++ headers, all built by Buck2.
- The `nightly` pre-release is rebuilt each day the default branch has changed. The notes of each release give the build date, the commit, and the steps to install the module in `DEVKIT:\FlashEx`.

### Documentation

- Add command specifications, the export table, the control dispatcher, the PGO runtime, per-domain parity records, and the parity summary under `docs/re-notes`.
- Add the hardware differential results (`parity/hardware-commands.txt`, `parity/hardware-variances.txt`): 1060 exchanges over 138 commands, 1042 equal, 18 equal outside varying fields, 0 differ; and the checks run outside the command list.
- Document the kd host deployment loop, kdnet setup, and differential testing in `DEVELOPING.md`.
