use std::{io, time::Duration};

use bitflags::bitflags;
use bstr::ByteSlice;
use nix::poll::PollTimeout;

use crate::{
  builtin::quote,
  err,
  expand::{Word, alias},
  match_loop, out,
  procio::{self, Sink},
  sherr, signal,
  state::{
    Shed, params,
    terminal::Terminal,
    vars::{ShStr, VarFlags, VarKind},
  },
  util::{
    self,
    error::{ShErrKind, ShResult, ShResultExt},
    strops::{self, ParseBytes},
    ui,
  },
  varstr,
};

use super::{super::procio::Sinks, opt::OptSpec};

const CHUNK_SIZE: usize = 4096; // 4kb

bitflags! {
  pub struct ReadFlags: u32 {
    const NO_ESCAPE = 	0b0000_0001;
    const NO_ECHO = 		0b0000_0010;
    const ARRAY = 			0b0000_0100;
    const N_CHARS = 		0b0000_1000;
    const TIMEOUT = 		0b0001_0000;
    const QUOTED  = 		0b0010_0000;
  }
}
pub(super) struct Read;
impl super::Builtin for Read {
  fn opts(&self) -> Vec<OptSpec> {
    vec![
      OptSpec::new_short("no-escape", b'r'),
      OptSpec::new_short("no-echo", b's'),
      OptSpec::new_long("quoted").short(b'q'),
      OptSpec::new_short("array", b'a').argc(1),
      OptSpec::new_short("n-chars", b'n').argc(1),
      OptSpec::new_short("timeout", b't').argc(1),
      OptSpec::new_short("prompt", b'p').argc(1),
      OptSpec::new_short("delim", b'd').argc(1),
    ]
  }
  fn execute(&self, mut args: super::BuiltinArgs) -> ShResult<()> {
    let mut flags           = ReadFlags::empty();
    let mut prompt          = None;
    let mut timeout         = None;
    let mut max_bytes       = None;
    let mut array_name      = None;
    let mut delim           = b'\n';
    let     (arg_vec, opts) = args.take_argv();

    for opt in opts {
      match opt.key() {
        "array" => {
          let arr = opt.value()?;
          array_name = Some(varstr!("{arr}"));
        }
        "n-chars" => {
          let n = opt.value()?;
          let bytes = n
            .parse_bytes::<usize>()
            .map_err(|()| sherr!(ExecFail @ opt.span(), "invalid byte count '{n}'"))?;
          max_bytes = Some(bytes);
        }
        "prompt" => {
          let p = opt.value()?;
          prompt = Some(varstr!("{p}"));
        }
        "delim" => {
          let d = opt.value()?;

          // empty argument means NUL byte
          delim = d.chars().map(|c| c as u8).next().unwrap_or(b'\0');
        }
        "timeout" => {
          let t = opt.value()?;
          let millis: i32 = if t.trim() == b"0" {
            0
          } else if let Ok(secs) = t.trim().to_str_lossy().parse::<f64>() {
            Duration::try_from_secs_f64(secs)
              .map_err(|_| sherr!(ExecFail @ opt.span(), "invalid timeout '{t}'").with_code(2))?
              .as_millis()
              .clamp(1, i32::MAX as u128) as i32
          } else {
            let span = opt.span();
            let micros = strops::TimeReader::parse_dur(&t.to_str_lossy())
              .promote_err(span)
              .with_code(2)?;
            if micros < 0 {
              return Err(sherr!(ExecFail @ span, "timeout cannot be negative").with_code(2));
            }
            Duration::from_micros(micros.cast_unsigned())
              .as_millis()
              .clamp(1, i32::MAX as u128) as i32
          };
          timeout = Some(millis);
        }
        "quoted"    => flags |= ReadFlags::QUOTED | ReadFlags::NO_ESCAPE,
        "no-escape" => flags |= ReadFlags::NO_ESCAPE,
        "no-echo"   => flags |= ReadFlags::NO_ECHO,
        _ => return Err(sherr!(ExecFail @ opt.span(), "unexpected flag '{opt}'").with_code(2)),
      }
    }

    // `read -t 0` polls without consuming or assigning: status 0 if input is
    // available on stdin right now, non-zero otherwise (matches bash).
    if timeout == Some(0) {
      let has_data = Shed::sinks(Sinks::input_available);
      return util::with_status(has_data);
    }

    if let Some(p) = prompt {
      err!("{p}");
    }

    let _guard = procio::stdin_is_tty().then(|| {
      if flags.contains(ReadFlags::NO_ECHO) {
        Shed::term_mut(Terminal::cooked_no_echo_guard)
      } else {
        Shed::term_mut(Terminal::cooked_mode_guard)
      }
    });

    let input = do_read(
      delim,
      !flags.contains(ReadFlags::NO_ESCAPE),
      timeout,
      max_bytes,
    )?;

    if let Some(arr) = array_name {
      field_split_arr(&input, &arr, flags.contains(ReadFlags::QUOTED))
    } else {
      if flags.contains(ReadFlags::QUOTED) {
        field_split_vars_quoted(&input, &arg_vec).promote_err(args.span())
      } else {
        field_split_vars(&input, &arg_vec).promote_err(args.span())
      }
    }
  }
}

fn do_read(
  delim: u8,
  escape_aware: bool,
  timeout: Option<i32>,
  max_bytes: Option<usize>,
) -> ShResult<Vec<u8>> {
  let sink = procio::stdin_sink()?;

  if timeout.is_none() && sink.seek(io::SeekFrom::Current(0)).is_ok() {
    seeking_read(&*sink, delim, escape_aware, max_bytes)
  } else {
    walking_read(&*sink, delim, escape_aware, timeout, max_bytes)
  }
}

fn walking_read(
  sink: &dyn Sink,
  delim: u8,
  escape_aware: bool,
  timeout: Option<i32>,
  max_bytes: Option<usize>,
) -> ShResult<Vec<u8>> {
  let mut buf     = vec![];
  let mut escaped = false;
  let     timeout = timeout.map(PollTimeout::try_from).and_then(Result::ok);

  loop {
    let ready = match sink.poll(timeout) {
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {
        if signal::sigint_pending() {
          Shed::set_status(130);
          return Ok(Vec::new());
        }
        if signal::has_actionable_pending() {
          Shed::set_status(1);
          return Ok(buf);
        }
        continue; // untrapped SIGCHLD/SIGWINCH etc., retry the poll
      }
      Err(e) => return Err(e.into()),
    };
    if ready == 0 {
      Shed::set_status(1);
      return Ok(buf); // timeout
    }

    let mut in_buf = [0u8; 1];
    let n = match sink.read(&mut in_buf) {
      Ok(n) => n,
      Err(e) if e.kind() == io::ErrorKind::Interrupted => {
        if signal::sigint_pending() {
          Shed::set_status(130);
          return Ok(Vec::new());
        }
        if signal::has_actionable_pending() {
          Shed::set_status(1);
          return Ok(buf);
        }
        continue; // untrapped SIGCHLD/SIGWINCH etc., retry the read
      }
      Err(e) => return Err(e.into()),
    };

    if n == 0 {
      Shed::set_status(1);
      return Ok(buf); // EOF
    }

    if escape_aware && escaped {
      escaped = false;
      if in_buf[0] != b'\n' {
        buf.push(in_buf[0]);
        if let Some(max) = max_bytes
          && buf.len() >= max
        {
          break;
        }
      }
    } else if in_buf[0] == delim {
      break;
    } else if escape_aware && in_buf[0] == b'\\' {
      escaped = true;
    } else {
      buf.push(in_buf[0]);
      if let Some(max) = max_bytes
        && buf.len() >= max
      {
        break;
      }
    }
  }

  Shed::set_status(0);
  Ok(buf)
}

fn delim_scan(delim: u8, slice: &[u8], escape_aware: bool) -> Option<usize> {
  if !escape_aware {
    return slice.iter().position(|&b| b == delim);
  }

  let mut byte_enum = slice.iter().enumerate();
  match_loop!(byte_enum.next() => (i,&byte) => byte, {
    b'\\' => {
      byte_enum.next();
    },
    _ if byte == delim => return Some(i),
    _ => {}
  });
  None
}

fn seeking_read(
  sink: &dyn Sink,
  delim: u8,
  escape_aware: bool,
  max_bytes: Option<usize>,
) -> ShResult<Vec<u8>> {
  let mut buf              = [0u8; CHUNK_SIZE];
  let mut line             = Vec::new();
  let mut last_was_escaped = false;

  loop {
    let scan_start = usize::from(last_was_escaped && escape_aware);

    let n = match sink.read(&mut buf) {
      Ok(0) => {
        if line.is_empty() {
          Shed::set_status(1);
          return Ok(Vec::new());
        }
        return finalize(line, escape_aware);
      }
      Ok(n) => n,

      Err(e) if e.kind() == io::ErrorKind::Interrupted => {
        if signal::sigint_pending() {
          // we got ctrl+c
          Shed::set_status(130);
          return Ok(Vec::new());
        }
        if signal::has_actionable_pending() {
          Shed::set_status(1);
          return finalize(line, escape_aware);
        }
        continue;
      }
      Err(e) => return Err(e.into()),
    };

    let chunk      = &buf[..n];
    let scan_slice = &chunk[scan_start..];

    if let Some(pos_in_scan) = delim_scan(delim, scan_slice, escape_aware) {
      let pos = scan_start + pos_in_scan;
      line.extend_from_slice(&chunk[..pos]);
      let consumed = pos + 1; // include the delimiter
      let leftover = n - consumed;
      if leftover > 0 {
        // lseek backwards to the delimiter's position
        // next read starts there
        sink.seek(io::SeekFrom::Current(-(leftover as i64)))?;
      }
      return finalize(line, escape_aware);
    }

    line.extend_from_slice(chunk);

    if escape_aware && n > 0 {
      let mut escaped = false;
      let mut i       = n;

      while i > scan_start {
        i -= 1;
        if chunk[i] != b'\\' {
          break;
        }
        escaped = !escaped;
      }

      last_was_escaped = escaped;
    } else {
      last_was_escaped = false;
    }

    if let Some(max) = max_bytes
      && line.len() >= max
    {
      let leftover = line.len() - max;
      if leftover > 0 {
        sink.seek(io::SeekFrom::Current(-(leftover as i64)))?;
        line.truncate(max);
      }
      return finalize(line, escape_aware);
    }
  }
}

fn finalize(mut line: Vec<u8>, escape_aware: bool) -> ShResult<Vec<u8>> {
  Shed::set_status(0);
  if escape_aware {
    line = unescape(&line);
  }
  Ok(line)
}

fn unescape(line: &[u8]) -> Vec<u8> {
  let mut out       = Vec::with_capacity(line.len());
  let mut byte_enum = line.iter();

  match_loop!(byte_enum.next() => &byte => byte, {
    b'\\' => {
      match byte_enum.next() {
        Some(&b'\n') | None => {}
        Some(&next) => out.push(next),
      }
    },
    _ => out.push(byte)
  });

  out
}

/// Merge zero-width fields into the following one. A field that renders to no
/// glyphs (a lone SGR color escape, say) can't stand alone, so it attaches to
/// the next field. Genuine empty fields (zero bytes, from adjacent
/// non-whitespace IFS delimiters) are kept, since those carry meaning. This
/// deliberately diverges from bash, which would leave the escape orphaned;
/// the divergence makes splitting colored, column-aligned command output
/// (`eza`, `ls`, `ps`) survive positional indexing.
fn glue_zero_width(fields: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
  let mut out    : Vec<Vec<u8>> = Vec::with_capacity(fields.len());
  let mut pending: Vec<u8>      = Vec::new();

  for field in fields {
    if !field.is_empty() && ui::calc_str_width(&String::from_utf8_lossy(&field)) == 0 {
      pending.extend_from_slice(&field);
    } else if pending.is_empty() {
      out.push(field);
    } else {
      pending.extend_from_slice(&field);
      out.push(std::mem::take(&mut pending));
    }
  }

  // a dangling zero-width run (e.g. a trailing reset) has nothing to attach to
  if !pending.is_empty() {
    out.push(pending);
  }

  out
}

/// Join byte-slice fields with `sep` (no trailing separator).
fn join_fields(fields: &[Vec<u8>], sep: &[u8]) -> Vec<u8> {
  let mut out = Vec::new();
  for (i, f) in fields.iter().enumerate() {
    if i > 0 {
      out.extend_from_slice(sep);
    }
    out.extend_from_slice(f);
  }
  out
}

fn field_split_vars(input: &[u8], vars: &[Word]) -> ShResult<()> {
  if vars.is_empty() {
    Shed::vars_mut(|v| {
      v.set_var(
        b"REPLY",
        VarKind::string(ShStr::from(input)),
        VarFlags::empty(),
      )
    })?;
    return Ok(());
  }

  let sep    = params::get_separators();
  let fields = strops::ifs_split(input, sep.as_bytes(), Some(vars.len()));

  for (i, name) in vars.iter().enumerate() {
    let value: &[u8] = fields.get(i).map_or(&[][..], Vec::as_slice);

    Shed::vars_mut(|v| v.set_var(name, VarKind::string(ShStr::from(value)), VarFlags::empty()))?;
  }

  Ok(())
}

fn field_split_vars_quoted(input: &[u8], vars: &[Word]) -> ShResult<()> {
  let fields = glue_zero_width(quote::unquote_raw(input)?);

  if vars.is_empty() {
    let joined = join_fields(&fields, b" ");
    Shed::vars_mut(|v| {
      v.set_var(
        b"REPLY",
        VarKind::string(ShStr::from(joined)),
        VarFlags::empty(),
      )
    })?;
    return Ok(());
  }

  let mut var_names = vars.iter().enumerate().peekable();

  while let Some((i, name)) = var_names.next() {
    let value = if var_names.peek().is_none() {
      fields.get(i..).map(|f| join_fields(f, b" "))
    } else {
      fields.get(i).cloned()
    };

    Shed::vars_mut(|v| {
      v.set_var(
        name,
        VarKind::string(ShStr::from(value.unwrap_or_default())),
        VarFlags::empty(),
      )
    })?;
  }

  Ok(())
}

fn field_split_arr(input: &[u8], arr_name: &[u8], quoted: bool) -> ShResult<()> {
  if arr_name.is_empty() {
    return Err(sherr!(ExecFail, "read: Array name cannot be empty"));
  }

  let sep = params::get_separators();
  let fields = if quoted {
    glue_zero_width(quote::unquote_raw(input)?)
  } else {
    glue_zero_width(strops::ifs_split(input, sep.as_bytes(), None))
  };

  Shed::vars_mut(|v| {
    v.set_var(
      arr_name,
      VarKind::arr(fields.into_iter().map(ShStr::from)),
      VarFlags::empty(),
    )
  })
}

pub(super) struct ReadKey;
impl super::Builtin for ReadKey {
  fn opts(&self) -> Vec<OptSpec> {
    vec![
      OptSpec::new_short("prompt", b'p').argc(1),
      OptSpec::new_short("whitelist", b'w').argc(1),
      OptSpec::new_short("blacklist", b'b').argc(1),
    ]
  }
  fn execute(&self, args: super::BuiltinArgs) -> ShResult<()> {
    if !args.no_arguments() {
      return Err(sherr!(ParseErr @ args.span(), "too many arguments").with_code(2));
    }
    if !Shed::term(Terminal::isatty) {
      return util::with_status(1);
    }

    let mut whitelist = None;
    let mut blacklist = None;
    let mut prompt    = None;
    let mut status    = 0;

    for opt in args.options() {
      match opt.key() {
        "prompt" => {
          prompt = Some(opt.value()?);
        }
        "whitelist" => {
          whitelist = Some(opt.value()?);
        }
        "blacklist" => {
          blacklist = Some(opt.value()?);
        }
        _ => {
          return Err(
            sherr!(ExecFail @ opt.span(), "readkey: Unexpected flag '{opt}'").with_code(2),
          );
        }
      }
    }

    if let Some(prompt) = prompt {
      err!("{prompt}");
    }

    let key = {
      let _raw = Shed::term_mut(Terminal::raw_mode_guard);
      if let Err(e) = Shed::term_mut(Terminal::read) {
        match e.kind() {
          ShErrKind::LoopBreak(_)    => return util::with_status(1),
          ShErrKind::LoopContinue(_) => return util::with_status(0),
          _ => return Err(e).promote_err(args.span()),
        }
      }

      let mut keys = Shed::term_mut(Terminal::drain_keys);
      if keys.is_empty() {
        return util::with_status(1);
      }

      keys.remove(0)
    };

    let vim_seq = key.as_vim_seq();

    if let Some(wl) = whitelist {
      let allowed = alias::expand_keymap(&wl.to_str_lossy());
      if !allowed.contains(&key) {
        status = 1;
      }
    }
    if let Some(bl) = blacklist {
      let disallowed = alias::expand_keymap(&bl.to_str_lossy());
      if disallowed.contains(&key) {
        status = 1;
      }
    }

    out!("{vim_seq}");

    util::with_status(status)
  }
}

#[cfg(test)]
mod tests {
  use crate::set_var;
  use crate::state::terminal::Terminal;
  use crate::state::vars::ShStr;
  use crate::state::{self, Shed, vars::VarKind};
  use crate::tests::testutil::{TestGuard, test_input};
  use crate::var;

  fn arr(name: &str) -> Vec<ShStr> {
    Shed::vars(|v| v.try_get_arr_elems(name.as_bytes())).unwrap()
  }

  // ===================== Basic read into REPLY =====================

  #[test]
  fn read_pipe_into_reply() {
    let _g = TestGuard::new();
    test_input("read < <(echo hello)").unwrap();
    let val = var!(b"REPLY");
    assert_eq!(val, "hello");
  }

  #[test]
  fn read_pipe_into_named_var() {
    let _g = TestGuard::new();
    test_input("read myvar < <(echo world)").unwrap();
    let val = var!(b"myvar");
    assert_eq!(val, "world");
  }

  #[test]
  fn read_preserves_non_utf8_bytes() {
    // Regression: `read` used to reject non-UTF-8 input ("read: invalid UTF-8").
    // It must now store the raw bytes verbatim, like bash.
    let _g = TestGuard::new();
    test_input("read x < <(printf 'a\\377b')").unwrap();
    assert_eq!(var!(b"x").as_bytes(), &b"a\xffb"[..]);
  }

  #[test]
  fn read_field_split_preserves_non_utf8_bytes() {
    let _g = TestGuard::new();
    test_input("read a b < <(printf 'x\\377y z')").unwrap();
    assert_eq!(var!(b"a").as_bytes(), &b"x\xffy"[..]);
    assert_eq!(var!(b"b").as_bytes(), &b"z"[..]);
  }

  // ===================== Field splitting =====================

  #[test]
  fn read_two_vars() {
    let _g = TestGuard::new();
    test_input("read a b < <(echo 'hello world')").unwrap();
    assert_eq!(var!(b"a"), "hello");
    assert_eq!(var!(b"b"), "world");
  }

  #[test]
  fn read_last_var_gets_remainder() {
    let _g = TestGuard::new();
    test_input("read a b < <(echo 'one two three four')").unwrap();
    assert_eq!(var!(b"a"), "one");
    assert_eq!(var!(b"b"), "two three four");
  }

  #[test]
  fn read_more_vars_than_fields() {
    let _g = TestGuard::new();
    test_input("read a b c < <(echo 'only')").unwrap();
    assert_eq!(var!(b"a"), "only");
    // b and c get empty strings since there are no more fields
    assert_eq!(var!(b"b"), "");
    assert_eq!(var!(b"c"), "");
  }

  #[test]
  fn read_collapses_whitespace_runs() {
    // Regression: column-aligned output (ls/eza/ps) pads with runs of spaces.
    // Default-IFS splitting must collapse them rather than emit empty fields.
    let _g = TestGuard::new();
    test_input("read -a f < <(echo 'a    b   c')").unwrap();
    assert_eq!(arr("f"), vec!["a", "b", "c"]);
  }

  #[test]
  fn read_arr_trims_leading_and_trailing_whitespace() {
    let _g = TestGuard::new();
    test_input("read -a f < <(printf '   a b   \\n')").unwrap();
    assert_eq!(arr("f"), vec!["a", "b"]);
  }

  #[test]
  fn read_vars_preserve_remainder_spacing() {
    // The last variable absorbs the rest of the line with its internal
    // whitespace intact, only trailing IFS-whitespace stripped.
    let _g = TestGuard::new();
    test_input("read a b < <(echo 'one   two   three')").unwrap();
    assert_eq!(var!(b"a"), "one");
    assert_eq!(var!(b"b"), "two   three");
  }

  #[test]
  fn read_arr_hard_ifs_keeps_empty_fields() {
    // Non-whitespace IFS delimiters are hard: adjacent ones yield empties.
    // The zero-width gluing pass must not swallow these (zero bytes != zero
    // display width).
    let _g = TestGuard::new();
    set_var!(b"IFS", VarKind::Str(":".into())).unwrap();
    test_input("read -a f < <(echo 'a::b')").unwrap();
    assert_eq!(arr("f"), vec!["a", "", "b"]);
  }

  #[test]
  fn read_ws_hard_ws_folds_into_one_separator() {
    // POSIX: `ws* hard ws*` is a single delimiter. `a , b` with IFS=' ,'
    // must yield two fields, not three (no spurious empty from trailing ws).
    let _g = TestGuard::new();
    set_var!(b"IFS", VarKind::Str(" ,".into())).unwrap();
    test_input("read -a f < <(echo 'a , b')").unwrap();
    assert_eq!(arr("f"), vec!["a", "b"]);
  }

  #[test]
  fn read_ws_hard_ws_scalar_split() {
    let g = TestGuard::new();
    set_var!(b"IFS", VarKind::Str(" ,".into())).unwrap();
    test_input("read x y < <(echo 'a , b'); echo \"[$x][$y]\"").unwrap();
    assert_eq!(g.read_output().trim(), "[a][b]");
  }

  #[test]
  fn read_arr_glues_orphan_escape_into_next_field() {
    // A bare color escape between whitespace renders to nothing, so it merges
    // into the following field rather than becoming its own. This is what lets
    // colored, column-aligned output (eza/ls) survive positional splitting.
    let _g = TestGuard::new();
    test_input(r"read -a f < <(printf '\x1b[34m foo bar\n')").unwrap();
    assert_eq!(arr("f"), vec!["\u{1b}[34mfoo", "bar"]);
  }

  #[test]
  fn read_arr_trailing_orphan_escape_is_kept() {
    // A dangling escape with nothing after it has no field to glue onto, so it
    // survives as its own element rather than being dropped.
    let _g = TestGuard::new();
    test_input(r"read -a f < <(printf 'foo \x1b[0m\n')").unwrap();
    assert_eq!(arr("f"), vec!["foo", "\u{1b}[0m"]);
  }

  #[test]
  fn read_q_preserves_quoted_whitespace_and_glues_escape() {
    // The quoted path honors single-quoting (so a name with runs of spaces is
    // kept verbatim, unlike whitespace-splitting), and still glues an orphan
    // color escape into the next field. This is what lets `read -q -a` parse
    // colored, quoted, column-aligned output (eza) losslessly.
    let _g = TestGuard::new();
    test_input(r#"read -q -a f < <(printf "\x1b[34m foo 'a   b   c'\n")"#).unwrap();
    assert_eq!(arr("f"), vec!["\u{1b}[34mfoo", "a   b   c"]);
  }

  // ===================== Custom IFS =====================

  #[test]
  fn read_custom_ifs() {
    let _g = TestGuard::new();
    set_var!(b"IFS", VarKind::Str(":".into())).unwrap();

    test_input("read x y z < <(echo 'a:b:c')").unwrap();
    assert_eq!(var!(b"x"), "a");
    assert_eq!(var!(b"y"), "b");
    assert_eq!(var!(b"z"), "c");
  }

  #[test]
  fn read_custom_ifs_remainder() {
    let _g = TestGuard::new();
    set_var!(b"IFS", VarKind::Str(":".into())).unwrap();

    test_input("read x y < <(echo 'a:b:c:d')").unwrap();
    assert_eq!(var!(b"x"), "a");
    assert_eq!(var!(b"y"), "b:c:d");
  }

  // ===================== Custom delimiter =====================

  #[test]
  fn read_custom_delim() {
    let _g = TestGuard::new();
    // -d sets the delimiter; printf sends "hello,world" - read stops at ','
    test_input("read -d , myvar < <(echo -n 'hello,world')").unwrap();
    assert_eq!(var!(b"myvar"), "hello");
  }

  #[test]
  fn read_custom_delim_escaped_is_literal() {
    // Regression: on the walking path (pipe/process-sub), `\<delim>` used to be
    // dropped entirely. It should become a literal delimiter char (backslash
    // consumed), matching bash and the seekable path.
    let _g = TestGuard::new();
    test_input(r"read -d : x < <(printf '%s' 'a\:b:')").unwrap();
    assert_eq!(var!(b"x"), "a:b");
  }

  // ===================== Status =====================

  #[test]
  fn read_status_zero() {
    let _g = TestGuard::new();
    test_input("read < <(echo hello)").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
  }

  #[test]
  fn read_eof_status_one() {
    let _g = TestGuard::new();
    // Empty input / EOF should set status 1
    test_input("read < <(echo -n '')").unwrap();
    assert_eq!(state::Shed::get_status(), 1);
  }

  #[test]
  fn read_t0_status_data_available() {
    // Regression: `read -t 0` must exit 0 when input is available (a refactor
    // once inverted this, hanging `read -t 0 <fifo || break` FIFO drains).
    let _g = TestGuard::new();
    test_input("read -t 0 <<< hello").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
  }

  #[test]
  fn read_t0_status_no_data() {
    let _g = TestGuard::new();
    test_input("read -t 0 < <(echo -n '')").unwrap();
    assert_eq!(state::Shed::get_status(), 1);
  }

  // ===================== readkey =====================

  /// Set the tty to raw mode at test start so subsequently `feed_tty`'d
  /// bytes pass through without the kernel buffering them until newline
  /// or interpreting special chars (Ctrl+D as VEOF, etc.).
  fn arm_raw_tty() {
    Shed::term_mut(Terminal::enforce_raw_mode).unwrap();
  }

  #[test]
  fn readkey_stores_into_named_var() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"a");
    test_input("readkey >@key").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"key"), "a");
  }

  #[test]
  fn readkey_with_no_var_writes_to_stdout() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"a");
    test_input("readkey").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    // The vim-seq for plain 'a' (no mods) is just "a".
    assert!(
      g.read_output().contains('a'),
      "expected 'a' in output, got: {:?}",
      g.read_output()
    );
  }

  #[test]
  fn readkey_whitelist_accepts_listed_char() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"y");
    test_input("readkey -w yn >@ans").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"ans"), "y");
  }

  #[test]
  fn readkey_whitelist_rejects_unlisted_char() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"x");
    test_input("readkey -w yn >@ans").unwrap();
    assert_eq!(state::Shed::get_status(), 1);
    assert_eq!(var!(b"ans"), "x");
  }

  #[test]
  fn readkey_blacklist_rejects_listed_char() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"q");
    test_input("readkey -b q >@ans").unwrap();
    assert_eq!(state::Shed::get_status(), 1);
    assert_eq!(var!(b"ans"), "q");
  }

  #[test]
  fn readkey_blacklist_accepts_unlisted_char() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"a");
    test_input("readkey -b q >@ans").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"ans"), "a");
  }

  #[test]
  fn readkey_prompt_writes_to_stderr() {
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"a");
    test_input("readkey -p 'pick one: ' >@k").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"k"), "a");
    assert!(
      g.read_output().contains("pick one: "),
      "expected prompt in output, got: {:?}",
      g.read_output()
    );
  }

  #[test]
  fn readkey_rejects_positional_arg() {
    let _g = TestGuard::new();
    arm_raw_tty();
    test_input("readkey bogus").ok();
    assert_eq!(state::Shed::get_status(), 2);
  }

  #[test]
  fn readkey_renders_special_key_as_vim_seq() {
    // Carriage return (Enter) — feeds \r, which the parser maps to
    // KeyCode::Enter, rendered as <Enter>.
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"\r");
    test_input("readkey >@k").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"k"), "<Enter>");
  }

  #[test]
  fn readkey_renders_ctrl_char_as_vim_seq() {
    // Ctrl+A is \x01, parsed as KeyCode::Char('a') with CTRL → "<C-a>".
    let g = TestGuard::new();
    arm_raw_tty();
    g.feed_tty(b"\x01");
    test_input("readkey >@k").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(var!(b"k"), "<C-a>");
  }

  // ===================== Read::execute remaining flags =====================

  #[test]
  fn read_r_flag_disables_escape_processing() {
    let _g = TestGuard::new();
    // Without -r the backslash would be consumed as an escape. With -r
    // it is preserved verbatim.
    test_input("read -r line < <(printf 'a\\\\b\\n')").unwrap();
    assert_eq!(var!(b"line"), "a\\b");
  }

  #[test]
  fn read_n_flag_limits_byte_count() {
    let _g = TestGuard::new();
    test_input("read -n 3 short < <(echo -n 'helloworld')").unwrap();
    assert_eq!(var!(b"short"), "hel");
  }

  #[test]
  fn read_n_flag_invalid_count_errors() {
    let _g = TestGuard::new();
    test_input("read -n notanumber line < <(echo hi)").unwrap();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn read_t_flag_invalid_value_errors() {
    let _g = TestGuard::new();
    test_input("read -t abc line < <(echo hi)").unwrap();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn read_a_flag_populates_array() {
    let _g = TestGuard::new();
    test_input("read -a arr < <(echo 'one two three')").unwrap();
    // Index into the array; an unspecified element returns empty.
    test_input("echo $arr[0]:$arr[1]:$arr[2]").unwrap();
    // Just verify that the array element accesses succeed and the
    // status is 0.
    assert_eq!(state::Shed::get_status(), 0);
  }

  #[test]
  fn read_p_flag_emits_prompt() {
    let g = TestGuard::new();
    test_input("read -p 'enter> ' line < <(echo hi)").unwrap();
    let out = g.read_output();
    assert!(out.contains("enter> "), "got: {out:?}");
    assert_eq!(var!(b"line"), "hi");
  }
}
