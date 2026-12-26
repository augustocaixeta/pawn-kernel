# Pawn Kernel

<img src=".github/languages/en-current.svg" alt="English"> <a href="README.pt-BR.md"><img src=".github/languages/pt-BR-other.svg" alt="Português"></a>

> [!IMPORTANT]
> It needs the **64-bit** open.mp server, for Windows or Linux, along with 64-bit plugins
> and components. That server has no release yet. It comes from the automatic [builds of
> open.mp][openmp], in the files `open.mp-win-x64` and `open.mp-linux-x86_64`, and GitHub
> asks for an account to download it.

A component for open.mp that runs your Pawn scripts as machine code. The scripts, the
compiler and the includes stay the same. You only copy one file to the server.

## What it is for

It is for gamemodes that do heavy work in their own code. The server does one thing at a
time: while a script works, everything else waits. With less waiting there is room for
more players, shorter timers and systems that would otherwise need a plugin.

<p><picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/charts/core-en-dark.svg">
  <img src=".github/charts/core-en-light.svg" alt="Use of a processor core, with the same work 30 times a second: 41% on the interpreter, 8.4% with PawnJIT, 1.3% with Pawn Kernel.">
</picture></p>

At 100% the server falls behind. The work is the five tasks [measured
below](#measured-times). One round of them takes 13.7 ms on the interpreter, 2.2 ms with
[PawnJIT][pawnjit] and 0.3 ms with Pawn Kernel.

## Where it acts

It acts on what a script does by itself. This one suggests the right command when a
player mistypes it:

```pawn
public OnPlayerCommandText(playerid, cmdtext[]) {
    new command = suggestCommand(cmdtext);
    if (command == -1) {
        return 0;
    }
    new message[64];
    format(message, sizeof(message), "Unknown command. Did you mean %s?", COMMANDS[command]);
    SendClientMessage(playerid, -1, message);
    return 1;
}
```

`suggestCommand` compares the text with 40 commands, letter by letter. That is the work
of the script, and goes from 413 to 6.6 µs. `format` and `SendClientMessage` are natives:
the server does that work, in the same time as before.

| In your script                                                      | With Pawn Kernel                            |
| ------------------------------------------------------------------- | ------------------------------------------- |
| Loops, arrays, `Float:`, your functions, text read letter by letter | Machine code                                |
| Natives: `SetPlayerPos`, `format`, textdraws, queries, files        | The same time as before                     |
| `OnGameModeInit` and the first second of the server                 | The interpreter, while the code is compiled |

## Measured times

<p><picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/charts/tasks-en-dark.svg">
  <img src=".github/charts/tasks-en-light.svg" alt="Time of each task on the interpreter, with PawnJIT and with Pawn Kernel. Primes up to 50,000: 6,423, 549 and 90 µs. 10,000 points rotated: 3,191, 1,096 and 16 µs. Tower of Hanoi with 15 discs: 3,664, 420 and 177 µs. A mistyped command: 413, 102 and 6.6 µs. 100 texts with format: 12.9, 9.4 and 6.3 µs.">
</picture></p>

- Each time is the middle one of three runs on the official open.mp 1.6.7, always on the
  same computer.
- PawnJIT only exists for the 32-bit server, so it ran there. The interpreter takes about
  the same time on both servers.
- The script was compiled with the default options of the Qawno editor, which add debug
  information. Without it (`-d0`), one round takes 7.7 ms on the interpreter, 1.7 ms with
  PawnJIT and the same 0.3 ms with Pawn Kernel.

[benchmark.pwn](benchmark/benchmark.pwn) prints these times on your own server. Then it
repeats the tasks 30 times a second, so you can compare the use of the processor with and
without the file.

## Install

1. Download the package for your system from [Releases][releases].
2. Copy `PawnKernel.dll`, or `PawnKernel.so` on Linux, to the `components` folder of the
   server.
3. Start the server. It prints a line for each script:

   ```
   [Pawn Kernel] 13 functions (13 optimized), 8 KB in 5 ms
   ```

The server does not wait for the compiled code. The interpreter runs the scripts until
it is ready, a bit over a second later for a gamemode with 5,000 functions. To go back,
delete the file.

## Limits

- The 64-bit server can crash while it opens a script that needs less than 32 KB of
  memory, with or without Pawn Kernel. `#pragma dynamic 8192` in small scripts avoids it.
- On Linux it needs glibc 2.31 or later, as in Ubuntu 20.04 and Debian 11.
- Profilers that watch a script line by line do not see the compiled functions.
- Pawn Kernel does not refuse an address in the unused memory between the heap and the
  stack. The interpreter does.
- Hook libraries change the code of a script while it runs, and Pawn Kernel follows
  them. A function that changes while it is running may still end with its old code.
  The next call runs the new one.

## How it works

Pawn Kernel reads each function from the loaded script and compiles it with
[Cranelift][cranelift], in one of two ways:

- **Optimized**, for the code that the Pawn compiler writes. Variables live in
  registers, arguments are passed directly and small functions become part of their
  callers.
- **Baseline**, for functions with handwritten assembly (`#emit`, `__emit`) that touches
  the stack. Slower than the optimized one, it keeps everything exactly where the
  interpreter would. The functions that call these stay optimized, and write their
  variables to the stack only for the call.

Code that a script changes, or enters where nobody expected, has no machine code at first.
It runs one instruction at a time while another thread compiles it. Your callbacks only
wait for the compiler after 50,000 instructions of the same function.

Functions that sleep or stop the script stay with the interpreter. Errors do not change:
a bad index, a wrong address or a full stack ends the call as it always did. A debugger
finds the line of the error, the functions that led to it and the values of the variables,
if the script has debug information.

The tests that come with [YSI][ysi] print the same as on the interpreter, with their
code compiled from the start: 1,124 tests with 2.3 million checks.

## Build

With Rust 1.98 or later installed, and the C++ tools of Visual Studio on Windows or GCC on
Linux:

```
cargo test
cargo build --release
```

Copy `target/release/pawn_kernel.dll` to the `components` folder as `PawnKernel.dll`. On
Linux the file is `libpawn_kernel.so`, and its name there is `PawnKernel.so`. The server
needs neither of the tools.

## Licence

[MIT](LICENSE). Cranelift belongs to the [Bytecode Alliance][cranelift] and has its own
licence, Apache-2.0 with the LLVM exception.

[releases]: https://github.com/augustocaixeta/pawn-kernel/releases
[openmp]: https://github.com/openmultiplayer/open.mp/actions/workflows/build.yml
[pawnjit]: https://github.com/1therealcloud/PawnJIT
[cranelift]: https://github.com/bytecodealliance/wasmtime/tree/main/cranelift
[ysi]: https://github.com/pawn-lang/YSI-Includes
