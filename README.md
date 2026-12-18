# xv6-riscv-rust: xv6, oxidized

This is a fork of MIT's [xv6-riscv](https://github.com/mit-pdos/xv6-riscv)
in which the kernel, the user programs and mkfs are rewritten in Rust.
In the Rust community, rewriting existing code in Rust is called
"oxidizing" it; this is xv6, oxidized. The original xv6 README is in
[README](README).

The port was done one C file at a time: each step replaced a file with
its Rust version and kept the kernel booting and usertests passing. Then
the code was reworked so that Rust's types carry what xv6 leaves to
comments and convention: locks that own the data they protect, RAII
guards for inodes, open files and file-system operations, owned page
tables and pages, and `Result` for fallible calls.

## What is where

- `kernel/`: the kernel, a Rust crate whose sources are in
  `kernel/src/` (`kernel/proc.c` became `kernel/src/proc.rs`, and so
  on). No C is left; only the four assembly files (`entry.S`,
  `swtch.S`, `trampoline.S`, `kernelvec.S`), the linker script and the
  headers they and the tests use remain beside it.
- `fs_layout/`: the on-disk file system format, shared by the kernel
  and mkfs, so the image mkfs writes is the one the kernel reads.
- `mkfs/`: mkfs, in Rust; it runs on the build machine and makes
  `fs.img`.
- `user/`: the user programs and their library, a Rust crate whose
  sources are in `user/src/` (see [user/README.md](user/README.md)).
  The tests stay in C (`user/usertests.c`), so that the same test
  program runs on both the C and the Rust kernel.
- The original C version is upstream xv6-riscv; the port starts from
  its commit `fa2ddcb`, and the `riscv` branch of this repository
  follows upstream.

## Building and running

You need what upstream xv6 needs (a RISC-V cross tool chain and QEMU
7.2 or later for riscv64), and Rust (stable) with the
`riscv64gc-unknown-none-elf` target, installed with
[rustup](https://rustup.rs). Then:

    make qemu

This builds the kernel, the user programs, mkfs and `fs.img`, and boots
xv6 in QEMU to a shell. To leave QEMU, type Ctrl-A, then x.

To run the tests, type `usertests` at the xv6 shell, or from the host:

    ./test-xv6.py usertests
    ./test-xv6.py crash     # crash recovery (Linux only: it uses ps --ppid)

### Linux (Debian, Ubuntu)

    sudo apt-get install gcc-riscv64-linux-gnu qemu-system-riscv
    rustup target add riscv64gc-unknown-none-elf
    git clone https://github.com/oraccha/xv6-riscv-rust.git
    cd xv6-riscv-rust
    make qemu

### macOS (Homebrew)

    brew install riscv64-elf-gcc qemu rustup
    export PATH=/opt/homebrew/opt/rustup/bin:$PATH   # see below
    rustup default stable
    rustup target add riscv64gc-unknown-none-elf
    git clone https://github.com/oraccha/xv6-riscv-rust.git
    cd xv6-riscv-rust
    make qemu

Homebrew's rustup is keg-only, so its `cargo` and `rustc` are not on
the `PATH` until you add `/opt/homebrew/opt/rustup/bin` (put the
`export` line in `~/.zshrc` to keep it; on an Intel Mac the prefix is
`/usr/local`). If Homebrew's `rust` formula is also installed, its
`cargo` must not come first: it has no RISC-V target, and the build
stops with "can't find crate for `core`". `which cargo` should print
the one under `rustup/bin`.

## License

MIT, as upstream xv6; see [LICENSE](LICENSE).
