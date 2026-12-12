# rust/user: the xv6 user programs in Rust

Every user program but the tests is here, in one crate. `make` builds it
and puts the binaries into fs.img in place of the C ones (see `RUPROGS`
in the Makefile). The C versions are in upstream xv6-riscv.

- `src/lib.rs`, `sys.rs`, `io.rs`, `heap.rs`: the library, in place of
  ulib.c, usys.pl, printf.c and umalloc.c:
  - the system calls, as safe functions over `&CStr`, slices and
    `Result`;
  - `print!`, `println!`, `eprint!`, `eprintln!`, `fprint!`, which
    buffer each call's output on the stack and never allocate;
  - umalloc.c's allocator as the global allocator, for `alloc`;
  - `entry!(main)`, the entry point, with the arguments as `Args`.
- `src/bin/*.rs`: the programs. Their behavior, messages and exit
  statuses are those of the C programs.

The tests stay in C (usertests): they run on both kernels, the C one
and the Rust one, so they must be the same programs on both.

## unsafe

All of it is in the library: the `ecall`s, reading argv, and the
allocator. The programs are `#![forbid(unsafe_code)]`, but grind, which
shrinks its memory with `sbrk(-n)` and so needs one `unsafe` block.

## Differences from C

- Output: printf.c writes one byte per `write()`; `print!` writes each
  call's output at once, so lines from processes running at the same
  time (stressfs) no longer interleave byte by byte.
- sh: a command is an enum (the C shell casts between structs with a
  shared `type` field), and words are slices of the line, made into C
  strings for `exec()` and `open()`.
- logstress: the C version memsets and writes 2000 bytes from a
  500-byte buffer; here the buffer is 2000 bytes.
- forktest: the C version is linked without printf to stay small. Here
  every program is 26-58 KB without debug information, and forktest
  still fills the process table.
