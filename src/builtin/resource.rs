use nix::{
  libc::rlim_t,
  sys::{
    resource::{Resource, getrlimit, setrlimit},
    stat::{self, Mode, umask},
  },
};

use crate::{
  outln, sherr,
  state::{
    Shed,
    vars::{ShStr, VarFlags, VarKind},
  },
  util::{
    self,
    error::{ShResult, ShResultExt},
    strops::{self, ParseBytes},
  },
  varstr,
};

use super::{
  ForkBehavior,
  opt::{Opt, OptSpec},
};

/// Which of a resource's two limits an operation applies to.
///
/// The defaults are asymmetric, per POSIX: a bare query reports the *soft*
/// limit, while a bare assignment applies to *both*. [`Which::Default`]
/// therefore is not a single limit, it is that pair of behaviours.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Which {
  Soft,
  Hard,
  Default,
}

enum LimitReq {
  Get,
  Set(rlim_t),
}

trait ResSpec {
  fn key(&self) -> &'static str;
  fn label(&self) -> &'static str;
  fn resource(&self) -> Resource;
  /// Bytes per recorded unit
  fn scale(&self) -> rlim_t;

  fn get(&self) -> ShResult<(rlim_t, rlim_t)> {
    getrlimit(self.resource()).map_err(|e| {
      sherr!(
        ExecFail,
        "failed to get {} limit: {e}", self.key()
      )
    })
  }

  fn set(&self, soft: rlim_t, hard: rlim_t) -> ShResult<()> {
    setrlimit(self.resource(), soft, hard).map_err(|e| {
      sherr!(
        ExecFail,
        "failed to set {} limit: {e}", self.key()
      )
    })
  }
}

macro_rules! res_spec {
  ($name:ident, $key:literal, $label:literal, $resource:expr, $scale:expr) => {
    res_spec!($name, $key, $label, $resource, $scale, {});
  };
  // A trait can only be implemented once per type, so a resource that needs to
  // override `get`/`set` passes the override in here rather than adding a
  // second `impl` block.
  ($name:ident, $key:literal, $label:literal, $resource:expr, $scale:expr, { $($extra:tt)* }) => {
    struct $name;
    impl ResSpec for $name {
      fn key(&self) -> &'static str {
        $key
      }
      fn label(&self) -> &'static str {
        $label
      }
      fn resource(&self) -> Resource {
        $resource
      }
      fn scale(&self) -> rlim_t {
        $scale
      }
      $($extra)*
    }
  };
}

res_spec!(
  Core,
  "core",
  "core file size              (blocks, -c)",
  Resource::RLIMIT_CORE,
  1024
);
res_spec!(
  FSize,
  "fsize",
  "file size                   (blocks, -f)",
  Resource::RLIMIT_FSIZE,
  1024
);
res_spec!(
  Fds,
  "fds",
  "open files                          (-n)",
  Resource::RLIMIT_NOFILE,
  1
);
res_spec!(
  Stack,
  "stack",
  "stack size                  (kbytes, -s)",
  Resource::RLIMIT_STACK,
  1024
);
res_spec!(
  VMem,
  "vmem",
  "virtual memory              (kbytes, -v)",
  Resource::RLIMIT_AS,
  1024
);
res_spec!(
  Procs,
  "procs",
  "max user processes                  (-u)",
  Resource::RLIMIT_NPROC,
  1,
  {
    // `RLIMIT_NPROC` is not portable, so this resource carries its own setter.
    fn set(&self, soft: rlim_t, hard: rlim_t) -> ShResult<()> {
      ulimit_nproc(soft, hard)
    }
  }
);

const RESOURCES: &[&dyn ResSpec] = &[&Core, &FSize, &Fds, &Stack, &Procs, &VMem];

/// The resource a bare `ulimit` reports. POSIX specifies `-f`.
const DEFAULT_RES: &dyn ResSpec = &FSize;

/// `RLIM_INFINITY` reads back as a sentinel rather than a number, so it is
/// reported the way every other shell reports it.
fn show_limit(value: rlim_t, scale: rlim_t) -> ShStr {
  if value == rlim_t::from(nix::libc::RLIM_INFINITY) {
    "unlimited".into()
  } else {
    let scaled = value / scale;
    varstr!("{scaled}")
  }
}

struct RLimits {
  which: Which,
  all  : bool,
  /// Requests in the order the flags were given, so `ulimit -n -c` reports in
  /// that order.
  reqs : Vec<(&'static dyn ResSpec, LimitReq)>,
}

impl RLimits {
  pub(crate) fn from_opts(opts: &[Opt]) -> ShResult<Self> {
    let mut which = Which::Default;
    let mut all   = false;
    let mut reqs  = vec![];

    for o in opts {
      // `-H` and `-S` are selectors rather than resources, and the last one
      // given wins, matching bash.
      match o.key() {
        "hard" => {
          which = Which::Hard;
          continue;
        }
        "soft" => {
          which = Which::Soft;
          continue;
        }
        "all" => {
          all = true;
          continue;
        }
        _ => (),
      }

      let Some(spec) = RESOURCES.iter().find(|r| r.key() == o.key()) else {
        return Err(sherr!(ParseErr @ o.span(), "invalid option: {o}").with_code(2));
      };

      let req = match o.value().ok() {
        None => LimitReq::Get,
        Some(arg) if arg.as_bytes() == b"unlimited" => {
          LimitReq::Set(rlim_t::from(nix::libc::RLIM_INFINITY))
        }
        Some(arg) => {
          let val = arg.parse_bytes::<rlim_t>().map_err(|()| {
            sherr!(ParseErr @ o.span(), "invalid argument for {o}: {arg}").with_code(2)
          })?;
          LimitReq::Set(val.saturating_mul(spec.scale()))
        }
      };

      reqs.push((*spec, req));
    }

    Ok(Self { which, all, reqs })
  }
}

pub(super) struct ULimit;
impl super::Builtin for ULimit {
  fn opts(&self) -> Vec<OptSpec> {
    vec![
      OptSpec::new_short("hard", b'H'),
      OptSpec::new_short("soft", b'S'),
      OptSpec::new_short("all", b'a'),
      OptSpec::new_short("fds", b'n').argc(1).optional(true),
      OptSpec::new_short("fsize", b'f').argc(1).optional(true),
      OptSpec::new_short("procs", b'u').argc(1).optional(true),
      OptSpec::new_short("stack", b's').argc(1).optional(true),
      OptSpec::new_short("core", b'c').argc(1).optional(true),
      OptSpec::new_short("vmem", b'v').argc(1).optional(true),
    ]
  }
  fn strict_opts(&self) -> bool {
    true
  }
  fn execute(&self, mut args: super::BuiltinArgs) -> ShResult<()> {
    let span      = args.span();
    let (_, opts) = args.take_argv();
    let RLimits { which, all, reqs } = RLimits::from_opts(&opts).promote_err(span)?;

    if all {
      for spec in RESOURCES {
        let (soft, hard) = spec.get().promote_err(span)?;
        let shown = match which {
          Which::Hard => hard,
          _           => soft,
        };
        outln!("{} {}", spec.label(), show_limit(shown, spec.scale()));
      }
      return util::with_status(0);
    }

    // No resource flag at all reports the file-size limit, which is what POSIX
    // specifies for the bare form.
    if reqs.is_empty() {
      let spec         = DEFAULT_RES;
      let (soft, hard) = spec.get().promote_err(span)?;

      let shown = match which {
        Which::Hard => hard,
        _           => soft,
      };

      outln!("{}", show_limit(shown, spec.scale()));
      return util::with_status(0);
    }

    for (spec, req) in reqs {
      let (soft, hard) = spec.get().promote_err(span)?;

      match req {
        LimitReq::Get => {
          let shown = match which {
            Which::Hard => hard,
            _           => soft,
          };

          outln!("{}", show_limit(shown, spec.scale()));
        }
        LimitReq::Set(val) => {
          // A bare assignment moves both, which is a one-way door on the hard
          // limit; `-S`/`-H` narrow it to one. The kernel rejects a hard limit
          // below the soft one, so that case needs no check here.
          let (soft, hard) = match which {
            Which::Soft    => (val, hard),
            Which::Hard    => (soft, val),
            Which::Default => (val, val),
          };

          spec.set(soft, hard).promote_err(span)?;
        }
      }
    }

    util::with_status(0)
  }
}

#[cfg(linux_like)]
fn ulimit_nproc(soft: rlim_t, hard: rlim_t) -> ShResult<()> {
  setrlimit(Resource::RLIMIT_NPROC, soft, hard).map_err(|e| {
    sherr!(
      ExecFail,
      "failed to set process limit: {e}"
    )
  })?;

  Ok(())
}

#[cfg(not(linux_like))]
fn ulimit_nproc(_soft: rlim_t, _hard: rlim_t) -> ShResult<()> {
  Err(sherr!(
    ExecFail,
    "ulimit -u (max user processes) is not supported on this platform",
  ))
}

fn format_symbolic(bits: stat::mode_t) -> String {
  let format_triple = |shift: stat::mode_t, prefix: &str| -> String {
    let     b = (bits >> shift) & 0o7;
    let mut s = String::from(prefix);
    if b & 4 == 0 {
      s.push('r');
    }
    if b & 2 == 0 {
      s.push('w');
    }
    if b & 1 == 0 {
      s.push('x');
    }
    s
  };
  [
    format_triple(6, "u="),
    format_triple(3, "g="),
    format_triple(0, "o="),
  ]
  .join(",")
}

pub(super) struct UMask;
impl super::Builtin for UMask {
  fn fork_behavior(&self) -> ForkBehavior {
    ForkBehavior::InPipeline
  }
  fn opts(&self) -> Vec<OptSpec> {
    vec![OptSpec::new_short("symbolic", b'S')]
  }
  #[expect(clippy::useless_conversion)]
  fn execute(&self, mut args: super::BuiltinArgs) -> ShResult<()> {
    let (arg_vec, opts) = args.take_argv();
    let symbolic        = opts.iter().any(|o| o.key() == "symbolic");

    let old             = umask(Mode::empty());
    umask(old);
    let old_bits = old.bits();

    if let Some(raw) = arg_vec.first() {
      if arg_vec.len() > 1 {
        return Err(sherr!(
          ParseErr @ args.span(),
          "umask takes at most one argument, got {}", arg_vec.len(),
        ));
      }

      if raw.to_str_lossy().chars().any(|c| c.is_ascii_digit()) {
        // Numeric mode: umask 022
        let mode_raw = stat::mode_t::from_str_radix(&raw.to_str_lossy(), 8)
          .map_err(|_| sherr!(ParseErr ? raw.span(), "invalid numeric umask: {raw}"))?;
        // need to use the mode_t type alias
        // since the int size varies between Linux/MacOS
        let mode = Mode::from_bits(mode_raw as stat::mode_t).ok_or_else(|| {
          sherr!(ParseErr ? raw.span(), "invalid umask value: {raw}").with_code(2)
        })?;
        change_umask(mode.bits());
      } else {
        // Symbolic mode: umask u=rwx,g=rx,o=
        let clauses = strops::parse_mode_clauses(&raw.to_str_lossy()).option_promote(raw.span())?;
        let allowed = strops::apply_mode_clauses(!u32::from(old_bits) & 0o777, &clauses);
        change_umask((!allowed & 0o777) as stat::mode_t);
      }
    } else if symbolic {
      let symbolic = format_symbolic(old_bits);
      outln!("{symbolic}");
    } else {
      outln!("{old_bits:04o}");
    }

    util::with_status(0)
  }
}

fn change_umask(mask: stat::mode_t) -> Mode {
  Shed::vars_mut(|v| {
    v.set_var(
      b"UMASK",
      VarKind::string(format!("{mask:04o}").into()),
      VarFlags::EXPORT | VarFlags::READONLY,
    )
  })
  .ok();
  umask(Mode::from_bits_truncate(mask))
}

#[cfg(test)]
mod tests {
  use crate::state;
  use crate::tests::testutil::{TestGuard, test_input};
  use nix::sys::resource::{Resource, getrlimit};
  use nix::sys::stat::{Mode, umask};

  // ===================== Integration =====================

  #[test]
  fn ulimit_set_core_zero() {
    let _g = TestGuard::new();
    // `-S` so the hard limit survives: a bare set lowers it too, and that is
    // irreversible for the rest of this process.
    test_input("ulimit -Sc 0").unwrap();
    let (soft, _) = getrlimit(Resource::RLIMIT_CORE).unwrap();
    assert_eq!(soft, 0);
  }

  #[test]
  fn ulimit_invalid_flag() {
    let _g = TestGuard::new();
    test_input("ulimit -z 100").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_non_numeric_value() {
    let _g = TestGuard::new();
    test_input("ulimit -n abc").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_status_zero() {
    let _g = TestGuard::new();
    test_input("ulimit -c 0").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
  }

  // ─── all branches via "set to current" no-ops ────────────────────
  // setrlimit accepts soft <= hard, so setting to the current soft is
  // always safe and exercises the per-flag setrlimit path without
  // breaking the test process.

  #[test]
  fn ulimit_no_opts_succeeds() {
    let _g = TestGuard::new();
    test_input("ulimit").unwrap();
    assert_eq!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_set_fds_to_current() {
    let _g           = TestGuard::new();
    let (current, _) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    test_input(format!("ulimit -n {current}")).unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(getrlimit(Resource::RLIMIT_NOFILE).unwrap().0, current);
  }

  #[test]
  #[cfg(linux_like)]
  fn ulimit_set_procs_to_current() {
    let _g           = TestGuard::new();
    let (current, _) = getrlimit(Resource::RLIMIT_NPROC).unwrap();
    test_input(format!("ulimit -u {current}")).unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(getrlimit(Resource::RLIMIT_NPROC).unwrap().0, current);
  }

  #[test]
  fn ulimit_set_stack_to_current() {
    let _g           = TestGuard::new();
    let (current, _) = getrlimit(Resource::RLIMIT_STACK).unwrap();
    // `-s` counts kbytes, so the round trip goes through blocks. `-S` keeps the
    // hard limit, which a bare set would lower to match.
    let blocks       = current / 1024;
    test_input(format!("ulimit -Ss {blocks}")).unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(getrlimit(Resource::RLIMIT_STACK).unwrap().0, blocks * 1024);
  }

  #[test]
  fn ulimit_set_vmem_to_current() {
    let _g           = TestGuard::new();
    let (current, _) = getrlimit(Resource::RLIMIT_AS).unwrap();
    if current == nix::libc::RLIM_INFINITY {
      return; // nothing to round trip against
    }
    // `-v` counts kbytes; see `ulimit_set_stack_to_current`.
    let blocks = current / 1024;
    test_input(format!("ulimit -Sv {blocks}")).unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(getrlimit(Resource::RLIMIT_AS).unwrap().0, blocks * 1024);
  }

  // ─── observable state change for core (the safe-to-vary one) ────

  #[test]
  fn ulimit_set_core_to_nonzero_value() {
    let _g        = TestGuard::new();
    let (_, hard) = getrlimit(Resource::RLIMIT_CORE).unwrap();
    // `-c` counts 1024-byte blocks, so the kernel sees the argument scaled.
    // `-S` keeps the hard limit intact: a bare set would lower it to match,
    // and lowering a hard limit cannot be undone, which would make every later
    // core test in this process collapse onto a hard cap of zero.
    let blocks    = 4u64;
    let expected  = blocks * 1024;
    if hard < expected {
      return; // no headroom in this process to test with
    }
    test_input(format!("ulimit -Sc {blocks}")).unwrap();
    assert_eq!(getrlimit(Resource::RLIMIT_CORE).unwrap().0, expected);
    // Restore to 0 to leave the test process where it was.
    let _ = nix::sys::resource::setrlimit(Resource::RLIMIT_CORE, 0, hard);
  }

  // ─── multi-flag invocation ───────────────────────────────────────

  #[test]
  fn ulimit_applies_multiple_options_in_one_call() {
    let _g               = TestGuard::new();
    let (fds_current, _) = getrlimit(Resource::RLIMIT_NOFILE).unwrap();
    test_input(format!("ulimit -Sc 0 -n {fds_current}")).unwrap();
    assert_eq!(state::Shed::get_status(), 0);
    assert_eq!(getrlimit(Resource::RLIMIT_CORE).unwrap().0, 0);
    assert_eq!(getrlimit(Resource::RLIMIT_NOFILE).unwrap().0, fds_current);
  }

  // ─── non-numeric value errors for each flag ──────────────────────

  #[test]
  fn ulimit_non_numeric_u() {
    let _g = TestGuard::new();
    test_input("ulimit -u abc").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_non_numeric_s() {
    let _g = TestGuard::new();
    test_input("ulimit -s abc").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_non_numeric_c() {
    let _g = TestGuard::new();
    test_input("ulimit -c abc").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn ulimit_non_numeric_v() {
    let _g = TestGuard::new();
    test_input("ulimit -v abc").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  // ===================== umask =====================

  fn with_umask(mask: nix::sys::stat::mode_t, f: impl FnOnce()) {
    let saved = umask(Mode::from_bits_truncate(mask));
    f();
    umask(saved);
  }

  #[test]
  fn umask_display_octal() {
    let g = TestGuard::new();
    with_umask(0o022, || {
      test_input("umask").unwrap();
    });
    assert_eq!(g.read_output(), "0022\n");
  }

  #[test]
  fn umask_display_symbolic() {
    let g = TestGuard::new();
    with_umask(0o022, || {
      test_input("umask -S").unwrap();
    });
    assert_eq!(g.read_output(), "u=rwx,g=rx,o=rx\n");
  }

  #[test]
  fn umask_display_symbolic_all_denied() {
    let g = TestGuard::new();
    with_umask(0o777, || {
      test_input("umask -S").unwrap();
    });
    assert_eq!(g.read_output(), "u=,g=,o=\n");
  }

  #[test]
  fn umask_display_symbolic_none_denied() {
    let g = TestGuard::new();
    with_umask(0o000, || {
      test_input("umask -S").unwrap();
    });
    assert_eq!(g.read_output(), "u=rwx,g=rwx,o=rwx\n");
  }

  #[test]
  fn umask_set_octal() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o022));
    test_input("umask 077").unwrap();
    let cur = umask(saved);
    assert_eq!(cur.bits(), 0o077);
  }

  #[test]
  fn umask_set_symbolic_equals() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o000));
    test_input("umask u=rwx,g=rx,o=rx").unwrap();
    let cur = umask(saved);
    assert_eq!(cur.bits(), 0o022);
  }

  #[test]
  fn umask_set_symbolic_plus() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o077));
    test_input("umask g+r").unwrap();
    let cur = umask(saved);
    // 0o077 with g+r (clear read bit in group) -> 0o037
    assert_eq!(cur.bits(), 0o037);
  }

  #[test]
  fn umask_set_symbolic_minus() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o022));
    test_input("umask o-r").unwrap();
    let cur = umask(saved);
    // 0o022 with o-r (set read bit in other) -> 0o026
    assert_eq!(cur.bits(), 0o026);
  }

  #[test]
  fn umask_set_symbolic_all() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o000));
    test_input("umask a=rx").unwrap();
    let cur = umask(saved);
    // a=rx -> deny w for all -> 0o222
    assert_eq!(cur.bits(), 0o222);
  }

  #[test]
  fn umask_set_symbolic_plus_all() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o777));
    test_input("umask a+rwx").unwrap();
    let cur = umask(saved);
    assert_eq!(cur.bits(), 0o000);
  }

  #[test]
  fn umask_set_symbolic_minus_all() {
    let _g    = TestGuard::new();
    let saved = umask(Mode::from_bits_truncate(0o000));
    test_input("umask a-rwx").unwrap();
    let cur = umask(saved);
    assert_eq!(cur.bits(), 0o777);
  }

  #[test]
  fn umask_invalid_octal() {
    let _g = TestGuard::new();
    test_input("umask 999").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn umask_too_many_args() {
    let _g = TestGuard::new();
    test_input("umask 022 077").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn umask_invalid_who() {
    let _g = TestGuard::new();
    test_input("umask z=rwx").ok();
    assert_ne!(state::Shed::get_status(), 0);
  }

  #[test]
  fn umask_status_zero() {
    let _g = TestGuard::new();
    with_umask(0o022, || {
      test_input("umask").unwrap();
    });
    assert_eq!(state::Shed::get_status(), 0);
  }
}
