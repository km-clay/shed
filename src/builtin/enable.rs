use std::sync::atomic::{AtomicU64, Ordering};

use bstr::ByteSlice;

use crate::{
  outln, sherr,
  state::{Shed, cache::CacheTab, logic::LogTab},
  util::{
    self,
    error::{ShResult, ShResultExt},
  },
};

use super::{BUILTIN_NAMES, opt::OptSpec};

const MASK_WORDS: usize = BUILTIN_NAMES.len().div_ceil(64);
const _: () = assert!(MASK_WORDS * 64 >= BUILTIN_NAMES.len());

static DISABLED_COUNT: AtomicU64 = AtomicU64::new(0);
static DISABLED_MASK: [AtomicU64; MASK_WORDS] = [const { AtomicU64::new(0) }; MASK_WORDS];

pub(crate) fn any_disabled() -> bool {
  DISABLED_COUNT.load(Ordering::Relaxed) != 0
}

pub(crate) fn disable_mask_bit(idx: usize) -> bool {
  let word = &DISABLED_MASK[idx / 64];
  let bit  = 1u64 << (idx % 64);

  word.load(Ordering::Relaxed) & bit != 0
}

/// Enable or disable a builtin by index.
///
/// Returns `true` if the builtin's state was changed, `false` if it was already in the desired state.
pub(crate) fn set_builtin(idx: usize, enable: bool) -> bool {
  let word_idx = idx / 64;
  let bit      = 1u64 << (idx % 64);

  if enable {
    let old = DISABLED_MASK[word_idx].fetch_and(!bit, Ordering::SeqCst);
    if old & bit != 0 {
      DISABLED_COUNT.fetch_sub(1, Ordering::SeqCst);
      true
    } else {
      false
    }
  } else {
    let old = DISABLED_MASK[word_idx].fetch_or(bit, Ordering::SeqCst);
    if old & bit == 0 {
      DISABLED_COUNT.fetch_add(1, Ordering::SeqCst);
      true
    } else {
      false
    }
  }
}

pub(crate) struct MaskSnapshot([u64; MASK_WORDS]);

pub(crate) fn snapshot_mask() -> MaskSnapshot {
  MaskSnapshot(std::array::from_fn(|i| {
    DISABLED_MASK[i].load(Ordering::SeqCst)
  }))
}

pub(crate) fn restore_mask(MaskSnapshot(words): MaskSnapshot) {
  let mut count   = 0;
  let mut changed = false;

  for (slot, word) in DISABLED_MASK.iter().zip(words) {
    changed |= slot.swap(word, Ordering::SeqCst) != word;
    count += u64::from(word.count_ones());
  }

  DISABLED_COUNT.store(count, Ordering::SeqCst);

  if changed {
    Shed::logic_mut(LogTab::invalidate_internal_cache);
    Shed::try_cache_mut(CacheTab::builtins_changed);
  }
}

pub(super) struct Enable;
impl super::Builtin for Enable {
  fn opts(&self) -> Vec<OptSpec> {
    vec![
      OptSpec::new_short("disable", b'n'),
      OptSpec::new_short("all", b'a'),
    ]
  }
  fn execute(&self, args: super::BuiltinArgs) -> ShResult<()> {
    let enable = !args.has_opt("disable");
    let all    = args.has_opt("all");

    if all && !args.no_arguments() {
      return Err(
        sherr!(ExecFail ? args.opt_span("all"), "arguments cannot be passed with the `-a` flag"),
      )
      .with_code(2);
    }

    if args.no_arguments() {
      // print current state

      for (i, (b, _)) in super::BUILTIN_TABLE.iter().enumerate() {
        let disabled = disable_mask_bit(i);

        if !all && disabled == enable {
          continue;
        }

        let name = b.to_str_lossy();

        if disabled {
          outln!("enable -n {name}")
        } else {
          outln!("enable {name}")
        }
      }

      return util::with_status(0);
    }

    let mut mutated = false;
    let mut error   = None;

    for arg in args.arguments() {
      if *arg.content() == *b"enable" {
        if error.is_none() {
          error = Some(sherr!(ExecFail ? arg.span(), "cannot enable/disable the `enable` builtin"));
        }
        continue;
      }

      let Some(idx) = super::lookup_builtin_idx(&arg.content()) else {
        if error.is_none() {
          error = Some(sherr!(ExecFail ? arg.span(), "unknown builtin `{arg}`"));
        }
        continue;
      };

      mutated |= set_builtin(idx, enable);
    }

    if mutated {
      Shed::logic_mut(LogTab::invalidate_internal_cache);
      Shed::try_cache_mut(CacheTab::builtins_changed);
    }

    match error {
      Some(e) => Err(e).with_code(2),
      None    => util::with_status(0),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::{BUILTIN_NAMES, MASK_WORDS, any_disabled, disable_mask_bit, set_builtin};
  use crate::builtin::{lookup_builtin, lookup_builtin_idx};
  use crate::state;
  use crate::tests::testutil::{TestGuard, test_input};

  fn reset_mask() {
    for idx in 0..BUILTIN_NAMES.len() {
      set_builtin(idx, true);
    }
  }

  /// The mask is a process-global static, so `TestGuard`'s thread-local reset
  /// does not cover it.
  struct MaskGuard;

  impl MaskGuard {
    fn new() -> Self {
      reset_mask();
      Self
    }
  }

  impl Drop for MaskGuard {
    fn drop(&mut self) {
      reset_mask();
    }
  }

  fn idx_of(name: &[u8]) -> usize {
    lookup_builtin_idx(name).expect("name is not in the builtin table")
  }

  #[test]
  fn mask_covers_every_builtin() {
    assert!(MASK_WORDS * 64 >= BUILTIN_NAMES.len());
    let _ = disable_mask_bit(BUILTIN_NAMES.len() - 1);
  }

  #[test]
  fn set_builtin_reports_only_real_changes() {
    let _m  = MaskGuard::new();
    let idx = idx_of(b"dirs");

    assert!(set_builtin(idx, false));
    assert!(!set_builtin(idx, false));
    assert!(set_builtin(idx, true));
    assert!(!set_builtin(idx, true));
  }

  #[test]
  fn enabling_an_untouched_builtin_keeps_others_disabled() {
    let _m    = MaskGuard::new();
    let first = idx_of(b".");
    let other = idx_of(b"echo");
    assert_eq!(first / 64, other / 64);

    set_builtin(first, false);
    set_builtin(other, true);

    assert!(disable_mask_bit(first));
    assert!(any_disabled());
    assert!(lookup_builtin(b".").is_none());
  }

  #[test]
  fn two_disabled_in_one_word_round_trip() {
    let _m = MaskGuard::new();
    let a  = idx_of(b".");
    let b  = idx_of(b":");
    assert_eq!(a / 64, b / 64);

    set_builtin(a, false);
    set_builtin(b, false);
    assert!(any_disabled());

    set_builtin(a, true);
    assert!(any_disabled());
    assert!(disable_mask_bit(b));

    set_builtin(b, true);
    assert!(!any_disabled());
  }

  #[test]
  fn disabled_builtin_is_not_found_as_a_command() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    test_input("dirs").ok();
    assert_eq!(state::Shed::get_status(), 127);
  }

  #[test]
  fn enable_restores_a_disabled_builtin() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    assert!(lookup_builtin(b"dirs").is_none());

    test_input("enable dirs").unwrap();
    assert!(lookup_builtin(b"dirs").is_some());
    assert_eq!(state::Shed::get_status(), 0);
  }

  #[test]
  fn listing_shows_only_disabled_with_n() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    test_input("enable -n").unwrap();
    assert_eq!(guard.read_output(), "enable -n dirs\n");
  }

  #[test]
  fn listing_omits_disabled_builtins_by_default() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    test_input("enable").unwrap();

    let out = guard.read_output();
    assert!(out.contains("enable echo\n"));
    assert!(!out.contains("enable dirs\n"));
    assert!(!out.contains("enable -n dirs\n"));
  }

  #[test]
  fn listing_with_all_shows_both_states() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    test_input("enable -a").unwrap();

    let out = guard.read_output();
    assert!(out.contains("enable -n dirs\n"));
    assert!(out.contains("enable echo\n"));
  }

  #[test]
  fn error_after_a_mutation_still_invalidates_fork_caches() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("f() { echo from-func; }").unwrap();
    test_input("x=$(f)").unwrap();
    test_input("enable -n echo nosuchthing 2>/dev/null").ok();
    test_input("y=$(f)").unwrap();
    test_input("printf '[%s]\\n' \"$y\"").unwrap();

    assert_eq!(guard.read_output(), "[from-func]\n");
  }

  #[test]
  fn an_internal_subshell_does_not_leak_a_disable() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("x=$( enable -n dirs )").unwrap();
    assert!(lookup_builtin(b"dirs").is_some());
    assert!(!any_disabled());
  }

  #[test]
  fn an_internal_subshell_sees_its_own_disable() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("x=$( enable -n dirs; dirs > /dev/null 2>&1; printf '%s' \"$?\" )").unwrap();
    test_input("printf '[%s]' \"$x\"").unwrap();

    assert_eq!(guard.read_output(), "[127]");
  }

  #[test]
  fn an_internal_subshell_inherits_disabled_builtins() {
    let guard = TestGuard::new();
    let _m    = MaskGuard::new();

    test_input("enable -n dirs").unwrap();
    test_input("x=$( dirs > /dev/null 2>&1; printf '%s' \"$?\" )").unwrap();
    test_input("printf '[%s]' \"$x\"").unwrap();

    assert_eq!(guard.read_output(), "[127]");
  }

  #[test]
  fn a_bad_name_does_not_stop_later_names() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("enable -n nosuchthing dirs 2>/dev/null").ok();
    assert_eq!(state::Shed::get_status(), 2);
    assert!(lookup_builtin(b"dirs").is_none());
  }

  #[test]
  fn all_flag_rejects_arguments() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("enable -a dirs 2>/dev/null").ok();
    assert_eq!(state::Shed::get_status(), 2);
  }

  #[test]
  fn enable_cannot_disable_itself() {
    let _g = TestGuard::new();
    let _m = MaskGuard::new();

    test_input("enable -n enable 2>/dev/null").ok();
    assert_eq!(state::Shed::get_status(), 2);
    assert!(lookup_builtin(b"enable").is_some());
  }
}
