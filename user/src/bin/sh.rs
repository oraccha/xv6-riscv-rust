//! sh: the shell.
//!
//! The C shell keeps parsed commands as structs that share a `type`
//! field and are cast to one another, and it NUL-terminates the words
//! in place in the line buffer. Here a command is an enum, and words are
//! slices of the line, made into C strings only for exec() and open().
//! The grammar, the messages and the exit statuses are those of sh.c.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::ffi::CString;
use alloc::vec::Vec;
use core::ffi::CStr;

use xv6_user::*;

entry!(main);

const MAXARGS: usize = 10;

/// A parsed command. Words are slices of the command line.
enum Cmd<'a> {
    Exec(Vec<&'a [u8]>),
    Redir { cmd: Box<Cmd<'a>>, file: &'a [u8], mode: i32, fd: Fd },
    Pipe(Box<Cmd<'a>>, Box<Cmd<'a>>),
    List(Box<Cmd<'a>>, Box<Cmd<'a>>),
    Back(Box<Cmd<'a>>),
}

/// sh.c's panic(): print the message and exit.
fn fatal(s: &str) -> ! {
    eprintln!("{}", s);
    exit(1)
}

/// Fork, or give up.
fn fork1() -> i32 {
    match fork() {
        Ok(pid) => pid,
        Err(_) => fatal("fork"),
    }
}

fn cstring(w: &[u8]) -> CString {
    // never fails: getcmd() cuts the line at its first NUL
    CString::new(w).unwrap_or_default()
}

/// Run cmd. Never returns.
fn runcmd(cmd: &Cmd) -> ! {
    match cmd {
        Cmd::Exec(argv) => {
            if argv.is_empty() {
                exit(1);
            }
            let args: Vec<CString> = argv.iter().map(|w| cstring(w)).collect();
            let refs: Vec<&CStr> = args.iter().map(|a| a.as_c_str()).collect();
            let _ = exec(refs[0], &refs);
            eprintln!("exec {} failed", io::show(refs[0]));
        }
        Cmd::Redir { cmd, file, mode, fd } => {
            let _ = close(*fd);
            if open(&cstring(file), *mode).is_err() {
                eprintln!("open {} failed", io::Bytes(file));
                exit(1);
            }
            runcmd(cmd);
        }
        Cmd::List(left, right) => {
            if fork1() == 0 {
                runcmd(left);
            }
            let _ = wait();
            runcmd(right);
        }
        Cmd::Pipe(left, right) => {
            let Ok((r, w)) = pipe() else { fatal("pipe") };
            if fork1() == 0 {
                let _ = close(STDOUT);
                let _ = dup(w);
                let _ = close(r);
                let _ = close(w);
                runcmd(left);
            }
            if fork1() == 0 {
                let _ = close(STDIN);
                let _ = dup(r);
                let _ = close(r);
                let _ = close(w);
                runcmd(right);
            }
            let _ = close(r);
            let _ = close(w);
            let _ = wait();
            let _ = wait();
        }
        Cmd::Back(cmd) => {
            if fork1() == 0 {
                runcmd(cmd);
            }
        }
    }
    exit(0)
}

/// Print the prompt and read a line into buf. None at end of file. As
/// in C, the line ends at a NUL, and one that starts with a NUL counts
/// as the end of file.
fn getcmd(buf: &mut [u8]) -> Option<&[u8]> {
    let _ = write(STDERR, b"$ ");
    buf.fill(0);
    let line = gets(buf);
    let line = &line[..line.iter().position(|&c| c == 0).unwrap_or(line.len())];
    if line.is_empty() { None } else { Some(line) }
}

fn main(_args: Args) -> i32 {
    // Make sure that three file descriptors are open.
    while let Ok(fd) = open(c"console", O_RDWR) {
        if fd.0 >= 3 {
            let _ = close(fd);
            break;
        }
    }

    // Read and run input commands.
    let mut buf = [0u8; 100];
    while let Some(line) = getcmd(&mut buf) {
        let start = line.iter().position(|&c| c != b' ' && c != b'\t').unwrap_or(line.len());
        let cmd = &line[start..];
        if cmd.first() == Some(&b'\n') {
            continue; // a blank command
        }
        if let Some(dir) = cmd.strip_prefix(b"cd ") {
            // chdir must be called by the parent, not the child.
            let dir = &dir[..dir.len().saturating_sub(1)]; // chop the \n
            if chdir(&cstring(dir)).is_err() {
                eprintln!("cannot cd {}", io::Bytes(dir));
            }
        } else {
            if fork1() == 0 {
                runcmd(&parsecmd(cmd));
            }
            let _ = wait();
        }
    }
    0
}

// Parsing

const WHITESPACE: &[u8] = b" \t\r\n\x0b";
const SYMBOLS: &[u8] = b"<|>&;()";

/// The tokens of a command line: words (`'a'`), and the symbols, with
/// `'+'` for `>>`. 0 at the end.
struct Parser<'a> {
    s: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn at(&self, i: usize) -> u8 {
        self.s.get(i).copied().unwrap_or(0)
    }

    fn skip_white(&mut self) {
        while self.pos < self.s.len() && WHITESPACE.contains(&self.s[self.pos]) {
            self.pos += 1;
        }
    }

    /// The next token, and its text.
    fn gettoken(&mut self) -> (u8, &'a [u8]) {
        self.skip_white();
        let q = self.pos;
        let mut ret = self.at(q);
        match ret {
            0 => {}
            b'|' | b'(' | b')' | b';' | b'&' | b'<' => self.pos += 1,
            b'>' => {
                self.pos += 1;
                if self.at(self.pos) == b'>' {
                    ret = b'+';
                    self.pos += 1;
                }
            }
            _ => {
                ret = b'a';
                while self.pos < self.s.len()
                    && !WHITESPACE.contains(&self.s[self.pos])
                    && !SYMBOLS.contains(&self.s[self.pos])
                {
                    self.pos += 1;
                }
            }
        }
        let tok = &self.s[q..self.pos];
        self.skip_white();
        (ret, tok)
    }

    /// Is the next character one of toks?
    fn peek(&mut self, toks: &[u8]) -> bool {
        self.skip_white();
        let c = self.at(self.pos);
        c != 0 && toks.contains(&c)
    }

    fn parseline(&mut self) -> Cmd<'a> {
        let mut cmd = self.parsepipe();
        while self.peek(b"&") {
            self.gettoken();
            cmd = Cmd::Back(Box::new(cmd));
        }
        if self.peek(b";") {
            self.gettoken();
            cmd = Cmd::List(Box::new(cmd), Box::new(self.parseline()));
        }
        cmd
    }

    fn parsepipe(&mut self) -> Cmd<'a> {
        let mut cmd = self.parseexec();
        if self.peek(b"|") {
            self.gettoken();
            cmd = Cmd::Pipe(Box::new(cmd), Box::new(self.parsepipe()));
        }
        cmd
    }

    /// Wrap cmd in the redirections that follow; the first is innermost.
    fn parseredirs(&mut self, mut cmd: Cmd<'a>) -> Cmd<'a> {
        while self.peek(b"<>") {
            let (tok, _) = self.gettoken();
            let (t, file) = self.gettoken();
            if t != b'a' {
                fatal("missing file for redirection");
            }
            let (mode, fd) = match tok {
                b'<' => (O_RDONLY, STDIN),
                b'>' => (O_WRONLY | O_CREATE | O_TRUNC, STDOUT),
                _ => (O_WRONLY | O_CREATE, STDOUT), // '+': >>
            };
            cmd = Cmd::Redir { cmd: Box::new(cmd), file, mode, fd };
        }
        cmd
    }

    fn parseblock(&mut self) -> Cmd<'a> {
        if !self.peek(b"(") {
            fatal("parseblock");
        }
        self.gettoken();
        let cmd = self.parseline();
        if !self.peek(b")") {
            fatal("syntax - missing )");
        }
        self.gettoken();
        self.parseredirs(cmd)
    }

    fn parseexec(&mut self) -> Cmd<'a> {
        if self.peek(b"(") {
            return self.parseblock();
        }
        // Redirections may come between the words; they all wrap the one
        // exec command, in the order they appear.
        let mut argv = Vec::new();
        let mut redirs = self.parseredirs(Cmd::Exec(Vec::new()));
        while !self.peek(b"|)&;") {
            let (tok, word) = self.gettoken();
            if tok == 0 {
                break;
            }
            if tok != b'a' {
                fatal("syntax");
            }
            argv.push(word);
            if argv.len() >= MAXARGS {
                fatal("too many args");
            }
            redirs = self.parseredirs(redirs);
        }
        put_argv(&mut redirs, argv);
        redirs
    }
}

/// Put argv into the exec command at the bottom of a chain of
/// redirections.
fn put_argv<'a>(cmd: &mut Cmd<'a>, argv: Vec<&'a [u8]>) {
    match cmd {
        Cmd::Exec(a) => *a = argv,
        Cmd::Redir { cmd, .. } => put_argv(cmd, argv),
        _ => unreachable!("only redirections wrap an exec command"),
    }
}

fn parsecmd(s: &[u8]) -> Cmd<'_> {
    let mut p = Parser { s, pos: 0 };
    let cmd = p.parseline();
    p.peek(b"");
    if p.pos != s.len() {
        eprintln!("leftovers: {}", io::Bytes(&s[p.pos..]));
        fatal("syntax");
    }
    cmd
}
