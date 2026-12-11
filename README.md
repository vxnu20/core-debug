<p align="center">
  <img src="icon.png" alt="Core Debug icon" width="128" height="128">
</p>

<h1 align="center">Core Debug</h1>

<p align="center">
  Microcontroller debugging for <a href="https://zed.dev">Zed</a> with OpenOCD and GDB
</p>

Core Debug is a [Zed](https://zed.dev) extension for debugging microcontroller firmware with
OpenOCD and GDB. It provides a workflow similar to
[cortex-debug](https://github.com/Marus/cortex-debug) for VS Code: start a session, and the
firmware is flashed, the target is reset, and execution stops at `main`.

## Contents

- [Features](#features)
- [Architecture](#architecture)
- [Dependencies](#dependencies)
- [Installation](#installation)
- [Configuration](#configuration)
- [Examples](#examples)
- [Peripheral registers (SVD)](#peripheral-registers-svd)
- [Debug console](#debug-console)
- [Troubleshooting](#troubleshooting)
- [License](#license)
- [Acknowledgements](#acknowledgements)

## Features

- Automatic OpenOCD startup and shutdown for each debug session
- `launch` mode (reset, flash, reset) and `attach` mode (connect without reset or flash)
- Run to a function after reset (`runToEntryPoint`), or stay halted at the reset vector (`breakAfterReset`)
- Line, function, conditional and hit-count breakpoints, which can also be changed while the target is running
- Step over, step into, step out and instruction-level stepping
- Pause, continue, and restart (target reset)
- Call stack, local variables with expandable structs and arrays, and CPU registers
- Hover and watch expressions
- Peripheral register view from the chip's SVD file, with decoded bit fields
- Memory reads
- GDB command access from the debug console
- Support for external GDB servers (SEGGER J-Link, pyOCD, QEMU)
- Works with any architecture supported by OpenOCD and GDB, including ARM Cortex-M, RISC-V and Xtensa (ESP32)

## Architecture

The project has two components:

| Component | Location | Description |
|---|---|---|
| Zed extension | `src/`, `extension.toml`, `debug_adapter_schemas/` | Registers the `CoreDebug` debug adapter with Zed, finds the GDB and OpenOCD executables, and applies default settings. Zed compiles it to WebAssembly. |
| Debug adapter | `adapter/` | `core-debug-adapter`, a native program that implements the [Debug Adapter Protocol](https://microsoft.github.io/debug-adapter-protocol/). It manages the OpenOCD and GDB processes and translates debugger requests into GDB/MI commands. |

## Dependencies

| Dependency | Purpose | Minimum version |
|---|---|---|
| [Zed](https://zed.dev) | Editor | Current stable release |
| [Rust (rustup)](https://rustup.rs) | Building the extension | Stable toolchain |
| [OpenOCD](https://openocd.org) | GDB server for the debug probe | 0.11 |
| GDB for the target architecture | Debugger | 9.0 |

### Rust

Rust must be installed through [rustup](https://rustup.rs). Zed builds dev extensions with the
rustup toolchain; Rust from a system package manager is not supported. After installing rustup,
add the WebAssembly target that Zed extensions are built for:

```sh
rustup target add wasm32-wasip2
```

### OpenOCD and GDB

**macOS** (with [Homebrew](https://brew.sh))

```sh
brew install open-ocd
brew install --cask gcc-arm-embedded
```

The `gcc-arm-embedded` cask installs the Arm GNU Toolchain, which includes `arm-none-eabi-gdb`.
You can also download the toolchain installer directly from
[Arm](https://developer.arm.com/downloads/-/arm-gnu-toolchain-downloads).

**Debian / Ubuntu**

```sh
sudo apt install openocd gdb-multiarch
```

**Fedora**

```sh
sudo dnf install openocd gdb
```

**Arch Linux**

```sh
sudo pacman -S openocd arm-none-eabi-gdb
```

**Windows**

- OpenOCD: [xPack OpenOCD](https://xpack-dev-tools.github.io/openocd-xpack/)
- GDB: [Arm GNU Toolchain](https://developer.arm.com/downloads/-/arm-gnu-toolchain-downloads)

Add both `bin` directories to your `PATH`.

**Other architectures**

| Target | GDB |
|---|---|
| ARM Cortex-M | `arm-none-eabi-gdb` ([Arm GNU Toolchain](https://developer.arm.com/downloads/-/arm-gnu-toolchain-downloads)) or `gdb-multiarch` |
| RISC-V | `riscv64-unknown-elf-gdb` or `gdb-multiarch` |
| ESP32 (Xtensa) | `xtensa-esp32-elf-gdb` (installed with [ESP-IDF](https://docs.espressif.com/projects/esp-idf/)) |
| ESP32-C3 / C6 (RISC-V) | `riscv32-esp-elf-gdb` (installed with ESP-IDF) |

ESP32 targets also require Espressif's OpenOCD fork (`openocd-esp32`), which ESP-IDF installs.

### Verifying the installation

```sh
cargo --version
openocd --version
arm-none-eabi-gdb --version    # or gdb-multiarch --version
```

## Installation

1. Install the [dependencies](#dependencies).

2. Clone the repository and build the debug adapter:

   ```sh
   git clone https://github.com/vxnu20/core-debug
   cd core-debug
   cargo install --path adapter
   ```

   This installs `core-debug-adapter` into Cargo's bin directory (`~/.cargo/bin` by default).
   Make sure that directory is on your `PATH`.

3. In Zed, open the command palette, run **zed: install dev extension**, and select the
   `core-debug` directory. Zed compiles and loads the extension.

### Updating

Pull the latest changes, rebuild the adapter, and rebuild the extension:

```sh
git pull
cargo install --path adapter --force
```

Then select **Rebuild** on Core Debug in Zed's extensions page, and start a new debug session.

### Custom adapter path

If Zed cannot find `core-debug-adapter` on `PATH`, set its location in Zed's `settings.json`:

```json
{
  "dap": {
    "CoreDebug": {
      "binary": "<path-to>/core-debug-adapter"
    }
  }
}
```

## Configuration

Debug sessions are defined in `.zed/debug.json` in your firmware project. A minimal configuration:

```json
[
  {
    "label": "Debug firmware",
    "adapter": "CoreDebug",
    "request": "launch",
    "executable": "build/firmware.elf",
    "configFiles": ["interface/stlink.cfg", "target/stm32f4x.cfg"],
    "runToEntryPoint": "main"
  }
]
```

Start a session with `debugger: start` (F4) and select the configuration.

Relative paths (`executable`, `svdFile`, `searchDir`) are resolved against the project root.
VS Code variables such as `${workspaceFolder}` are not supported; use a relative path, or Zed's
`$ZED_WORKTREE_ROOT` variable for the project root.

Option names follow cortex-debug, so existing `launch.json` configurations need only small
changes. The full schema is in
[`debug_adapter_schemas/CoreDebug.json`](debug_adapter_schemas/CoreDebug.json).

### Options

| Option | Type | Default | Description |
|---|---|---|---|
| `request` | string | required | `launch` (reset and flash) or `attach` (connect only) |
| `executable` | string | required for `launch` | Path to the firmware ELF file. Relative paths are resolved against `cwd`. |
| `cwd` | string | worktree root | Working directory for GDB and OpenOCD |
| `servertype` | string | `openocd` | `openocd` starts OpenOCD. `external` connects to a GDB server you start yourself. |
| `configFiles` | string[] | | OpenOCD configuration files (`-f`) |
| `searchDir` | string[] | | Additional OpenOCD script directories (`-s`) |
| `openOCDLaunchCommands` | string[] | | OpenOCD commands (`-c`) run after the configuration files |
| `serverpath` | string | `openocd` on `PATH` | Path to the OpenOCD executable |
| `serverArgs` | string[] | | Additional OpenOCD arguments |
| `gdbTarget` | string | | `host:port` of the GDB server when `servertype` is `external` |
| `gdbPath` | string | first match on `PATH` | Path to GDB. Searched in order: `arm-none-eabi-gdb`, `gdb-multiarch`, `gdb`. |
| `debuggerArgs` | string[] | | Additional GDB arguments |
| `svdFile` | string | | Chip SVD file for the peripheral register view. See [Peripheral registers (SVD)](#peripheral-registers-svd). |
| `runToEntryPoint` | string | | Function to run to after reset, e.g. `main` |
| `breakAfterReset` | boolean | `false` | Stay halted at the reset vector. Ignored when `runToEntryPoint` is set. |
| `preLaunchCommands` / `preAttachCommands` | string[] | | GDB commands run before connecting to the target |
| `overrideLaunchCommands` / `overrideAttachCommands` | string[] | | Commands that replace the default sequence run after connecting |
| `postLaunchCommands` / `postAttachCommands` | string[] | | GDB commands run after the target is ready |
| `overrideRestartCommands` | string[] | `monitor reset halt` | Commands run by the restart action |
| `postRestartCommands` | string[] | | GDB commands run after a restart |

### Session sequence

In `launch` mode, the adapter:

1. Starts OpenOCD with the configured files and a free GDB port.
2. Starts GDB, loads the ELF file, and runs `preLaunchCommands`.
3. Connects to the target and runs `monitor reset halt`, `load`, and `monitor reset halt`
   (or `overrideLaunchCommands`, if set).
4. Runs `postLaunchCommands`.
5. Runs to `runToEntryPoint` if set. Otherwise it resumes execution, or stays halted if
   `breakAfterReset` is `true`.

In `attach` mode, the adapter skips the reset and flash steps. The restart action resets the
target and runs to the entry point again, but does not reflash it.

## Examples

All examples below go inside the top-level array in `.zed/debug.json`. More configurations
are available in [`examples/debug.json`](examples/debug.json).

### STM32 with a build step

The `build` task runs before every session.

```json
{
  "label": "STM32F4 Nucleo",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["board/st_nucleo_f4.cfg"],
  "runToEntryPoint": "main",
  "build": { "command": "make", "args": ["-j8"] }
}
```

### Lower adapter clock

Recommended for long cables or clone probes.

```json
{
  "label": "STM32F103 (ST-Link clone)",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/stlink.cfg", "target/stm32f1x.cfg"],
  "openOCDLaunchCommands": ["adapter speed 1000"],
  "runToEntryPoint": "main"
}
```

### Semihosting

The firmware must be linked with `--specs=rdimon.specs`. Output appears in the debug console.

```json
{
  "label": "STM32L4 with semihosting",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/stlink.cfg", "target/stm32l4x.cfg"],
  "postLaunchCommands": ["monitor arm semihosting enable"],
  "runToEntryPoint": "main"
}
```

### Halt at the reset vector

Useful for debugging startup code and clock configuration.

```json
{
  "label": "STM32G4, halt after reset",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/stlink.cfg", "target/stm32g4x.cfg"],
  "breakAfterReset": true
}
```

### Project-local OpenOCD configuration

```json
{
  "label": "Custom board",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "searchDir": ["openocd"],
  "configFiles": ["my_board.cfg"],
  "runToEntryPoint": "main"
}
```

### Attach to a running target

Connects without resetting or flashing.

```json
{
  "label": "Attach to STM32H7",
  "adapter": "CoreDebug",
  "request": "attach",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/stlink.cfg", "target/stm32h7x.cfg"]
}
```

### Nordic nRF52 DK

```json
{
  "label": "nRF52 DK",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/zephyr/zephyr.elf",
  "configFiles": ["board/nordic_nrf52_dk.cfg"],
  "runToEntryPoint": "main"
}
```

### Raspberry Pi RP2040

Uses the Raspberry Pi Debug Probe or any CMSIS-DAP probe. Each core appears as a separate thread.

```json
{
  "label": "RP2040",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/blink.elf",
  "configFiles": ["interface/cmsis-dap.cfg", "target/rp2040.cfg"],
  "openOCDLaunchCommands": ["adapter speed 5000"],
  "runToEntryPoint": "main"
}
```

### Microchip SAMD21

```json
{
  "label": "SAMD21",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/cmsis-dap.cfg", "target/at91samdXX.cfg"],
  "runToEntryPoint": "main"
}
```

### RISC-V (GD32VF103)

```json
{
  "label": "GD32VF103",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "gdbPath": "riscv64-unknown-elf-gdb",
  "configFiles": ["interface/ftdi/olimex-arm-usb-tiny-h.cfg", "target/gd32vf103.cfg"],
  "runToEntryPoint": "main"
}
```

### ESP32 with ESP-IDF

`idf.py flash` runs as the build step. The debugger then resets the target and runs to `app_main`.

```json
{
  "label": "ESP32 WROVER-KIT",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/my_app.elf",
  "gdbPath": "xtensa-esp32-elf-gdb",
  "configFiles": ["board/esp32-wrover-kit-3.3v.cfg"],
  "preLaunchCommands": ["set remote hardware-watchpoint-limit 2"],
  "overrideLaunchCommands": ["monitor reset halt", "maintenance flush register-cache"],
  "runToEntryPoint": "app_main",
  "build": { "command": "idf.py", "args": ["flash"] }
}
```

### ESP32-C3 built-in USB-JTAG

Requires Espressif's OpenOCD fork. Set `serverpath` to its location in your ESP-IDF tools directory.

```json
{
  "label": "ESP32-C3",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/my_app.elf",
  "gdbPath": "riscv32-esp-elf-gdb",
  "serverpath": "<esp-idf-tools>/openocd-esp32/bin/openocd",
  "configFiles": ["board/esp32c3-builtin.cfg"],
  "overrideLaunchCommands": ["monitor reset halt", "maintenance flush register-cache"],
  "runToEntryPoint": "app_main",
  "build": { "command": "idf.py", "args": ["flash"] }
}
```

### SEGGER J-Link GDB server

Start the server first, for example
`JLinkGDBServer -device STM32F407VG -if SWD -speed 4000`.

```json
{
  "label": "J-Link",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "servertype": "external",
  "gdbTarget": "localhost:2331",
  "overrideLaunchCommands": ["monitor reset", "load", "monitor reset"],
  "overrideRestartCommands": ["monitor reset"],
  "runToEntryPoint": "main"
}
```

### pyOCD

Start the server first, for example `pyocd gdbserver -t nrf52840`.

```json
{
  "label": "pyOCD",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "servertype": "external",
  "gdbTarget": "localhost:3333",
  "runToEntryPoint": "main"
}
```

### QEMU (no hardware)

Start QEMU first:
`qemu-system-arm -M lm3s6965evb -nographic -kernel build/firmware.elf -S -gdb tcp::3333`

```json
{
  "label": "QEMU",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "servertype": "external",
  "gdbTarget": "localhost:3333",
  "overrideLaunchCommands": ["load"],
  "overrideRestartCommands": ["set $pc = Reset_Handler"],
  "runToEntryPoint": "main"
}
```

## Peripheral registers (SVD)

Set `svdFile` to the chip's [CMSIS SVD](https://open-cmsis-pack.github.io/svd-spec/) file to
inspect peripheral registers while the target is halted:

```json
{
  "label": "STM32F103 with peripherals",
  "adapter": "CoreDebug",
  "request": "launch",
  "executable": "build/firmware.elf",
  "configFiles": ["interface/stlink.cfg", "target/stm32f1x.cfg"],
  "svdFile": "STM32F103.svd",
  "runToEntryPoint": "main"
}
```

A **Peripherals** section then appears in the Variables panel, next to Locals and Registers:

```
Peripherals
  GPIOA                0x40010800
    CRL                0x44444444    u32 @ 0x40010800
      MODE0 [1:0]      0x0
      CNF0 [3:2]       0x1
      ...
```

- Registers are read from the target when a peripheral is expanded, so the values are always
  current for the halted target.
- Bit fields are decoded. When the SVD file defines enumerated values, they are shown by name,
  for example `0x1 (Output)`.
- Registers whose read has side effects (for example, a UART data register that clears on read)
  are not read automatically. Write-only registers are marked as such.
- Peripheral inheritance (`derivedFrom`), register arrays and clusters are supported.

SVD files are published by chip vendors, usually in the device's CMSIS pack. Common sources:

| Vendor | Source |
|---|---|
| STMicroelectronics | [STM32 SVD files](https://www.st.com/en/microcontrollers-microprocessors/stm32-32-bit-arm-cortex-mcus.html) (CAD Resources tab of each device), or [cmsis-svd-data](https://github.com/cmsis-svd/cmsis-svd-data) |
| Raspberry Pi | `src/rp2040/hardware_regs/RP2040.svd` in the [Pico SDK](https://github.com/raspberrypi/pico-sdk) |
| Nordic | `nrfx/mdk/*.svd` in [nrfx](https://github.com/NordicSemiconductor/nrfx) |
| Other vendors | [cmsis-svd-data](https://github.com/cmsis-svd/cmsis-svd-data) |

## Debug console

Input in Zed's debug console is sent to GDB as a CLI command, for example:

```
monitor reset
info registers
x/16xw 0x20000000
p/x SCB->CFSR
```

Input that starts with `-` is sent as a raw GDB/MI command. OpenOCD output is also shown in
the debug console.

## Troubleshooting

| Problem | Solution |
|---|---|
| `Failed to install extension: compiling Rust extension` | Run `zed: open log`. If the log says `running rustc: No such file or directory`, Zed cannot find the Rust toolchain. Make sure rustup's bin directory is on `PATH`, then restart Zed completely. |
| `Could not download core-debug-adapter` | Zed could not find the adapter on `PATH`. Build it with `cargo install --path adapter`, make sure Cargo's bin directory is on `PATH`, and restart Zed. Alternatively, set `dap.CoreDebug.binary` in `settings.json`. |
| `OpenOCD exited during startup` | Check that the probe is connected and that `configFiles` matches your probe and target. The OpenOCD output in the debug console shows the exact error. |
| No **Peripherals** section in the Variables panel | Check the debug console for `Loaded SVD` or an SVD warning. If neither appears, the adapter in use is older than the SVD feature: rebuild it with `cargo install --path adapter --force` and restart the debug session. Also check that `svdFile` is relative to the project root, and that the target is halted on the top stack frame. |
| `Could not find a GDB` | Install a GDB for your target, or set `gdbPath`. |
| The session stops somewhere other than `main` | Check that the ELF file was built with debug symbols (`-g`) and matches the firmware being flashed. |

## License

Released under the [MIT License](LICENSE).

## Acknowledgements

The design and configuration options are based on
[cortex-debug](https://github.com/Marus/cortex-debug) by Marcel Ball and contributors.
