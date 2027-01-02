//! RAII guards that snapshot and restore shell state (cwd, umask, scopes, shopts) on drop, plus the `defer!` macro.

use itertools::Itertools;
use nix::sys::stat;

use crate::{
  HashSet, builtin,
  eval::{
    execute,
    parse::{
      NdRule,
      ast::{Ast, NodeId},
    },
  },
  expand::Word,
  state::{
    Shed, params,
    scopes::ScopeStack,
    vars::{ShStr, Var, VarFlags},
  },
  try_var, util, var,
};

/// Wraps a value with a closure that runs when the guard is dropped, receiving
/// the value. Derefs to the value so it stays usable until then. The `Option`s
/// let `drop` (which only has `&mut self`) move both out to call the `FnOnce`.
pub(crate) struct ScopeGuard<T, F: FnOnce(T)> {
  value : Option<T>,
  dropfn: Option<F>,
}

impl<T, F: FnOnce(T)> std::ops::Deref for ScopeGuard<T, F> {
  type Target = T;
  fn deref(&self) -> &T {
    self.value.as_ref().unwrap()
  }
}

impl<T, F: FnOnce(T)> std::ops::DerefMut for ScopeGuard<T, F> {
  fn deref_mut(&mut self) -> &mut T {
    self.value.as_mut().unwrap()
  }
}

impl<T, F: FnOnce(T)> Drop for ScopeGuard<T, F> {
  fn drop(&mut self) {
    if let (Some(value), Some(dropfn)) = (self.value.take(), self.dropfn.take()) {
      dropfn(value);
    }
  }
}

/// Run `dropfn(value)` when the returned guard drops.
pub(crate) fn guard<T, F: FnOnce(T)>(value: T, dropfn: F) -> ScopeGuard<T, F> {
  ScopeGuard {
    value : Some(value),
    dropfn: Some(dropfn),
  }
}

/// Run the given statements when the enclosing scope exits (in reverse order of
/// declaration, like RAII). Replacement for `scopeguard::defer!`.
#[macro_export]
macro_rules! defer {
  ($($body:tt)*) => {
    let _guard = $crate::util::guards::guard((), move |()| { $($body)* });
  };
}

// ============================================================================
// ScopeGuard - RAII variable scope management
// ============================================================================

/// Execute commands registered by `defer`
/// Drop variables registered by `local`
fn guard_drop(_: ()) {
  if Shed::vars(ScopeStack::has_deferred_cmds) {
    util::with_saved_status(execute::dispatch_deferred_cmds);
  }

  Shed::vars_mut(ScopeStack::ascend);
}

/// Descend into a scope that mimics the isolation of forked subshells
///
/// The "global" namespace is still shared, but the 'ceiling' for new variables is set to the current scope,
/// so that they are dropped on return.
///
/// Additionally, stuff like 'umask', 'PWD', and shell options are restored to
/// their previous values on return
///
/// ## Safety
/// This calls `Shed::meta_mut` internally.
/// If this is called inside of another `meta()`/`meta_mut()` call, that is a `RefCell` panic.
pub(crate) fn isolation_guard(args: Option<Vec<Word>>) -> impl Drop {
  let ceiling_guard    = scope_ceiling_guard(args);
  let cwd_guard        = cwd_guard();
  let umask_guard      = umask_guard();
  let shopt_guard      = shopt_guard();
  let logic_guard      = logic_guard();
  let positional_guard = positional_guard();
  let mask_guard       = builtin_mask_guard();
  let fork             = Shed::meta_mut(|m| m.enter_fork(false));
  guard((), move |()| {
    drop(shopt_guard);
    drop(cwd_guard);
    drop(umask_guard);
    drop(positional_guard);
    drop(mask_guard);
    drop(logic_guard);
    drop(ceiling_guard);
    drop(fork);
  })
}

/// Snapshot the set of builtins `enable -n` has disabled, restoring it on drop.
pub(crate) fn builtin_mask_guard() -> impl Drop {
  let saved = builtin::snapshot_mask();
  guard(saved, builtin::restore_mask)
}

/// Snapshot the function/trap table, restoring it on drop.
pub(crate) fn logic_guard() -> impl Drop {
  let saved = Shed::logic(Clone::clone);
  guard(saved, |saved| {
    Shed::logic_mut(|l| *l = saved);
  })
}

/// Snapshot the positional parameters, restoring them on drop.
pub(crate) fn positional_guard() -> impl Drop {
  let saved = Shed::vars(|v| v.sh_argv().clone());
  guard(saved, |saved| {
    // restore positional args
    Shed::vars_mut(|v| {
      let scope = v.sh_argv_scope_mut();

      scope.clear_pos_args();
      scope.extend_args(saved.into_iter().skip(1));
    });
  })
}

/// Snapshot the shell options, restoring them on drop.
pub(crate) fn shopt_guard() -> impl Drop {
  let saved = Shed::shopts(Clone::clone);
  guard(saved, |saved| {
    Shed::shopts_mut(move |o| *o = saved);
  })
}

fn make_arg_vec(args: Option<Vec<Word>>) -> Option<Vec<ShStr>> {
  args.map(|a| a.into_iter().map(|s| s.content()).collect_vec())
}

pub(crate) fn scope_ceiling_guard(args: Option<Vec<Word>>) -> impl Drop {
  let arg_vec = make_arg_vec(args);
  Shed::vars_mut(|v| v.descend_with_ceiling(arg_vec));
  guard((), guard_drop)
}

pub(crate) fn function_scope_guard(args: Option<Vec<Word>>) -> impl Drop {
  let arg_vec = make_arg_vec(args);
  Shed::vars_mut(|v| v.descend_into_function(arg_vec));
  guard((), guard_drop)
}

pub(crate) fn cwd_guard() -> impl Drop {
  let saved = try_var!(b"PWD");
  guard(saved, |saved| {
    if let Some(cwd) = saved
      && var!(b"PWD") != cwd
    {
      let _ = std::env::set_current_dir(cwd);
    }
  })
}

pub(crate) fn umask_guard() -> impl Drop {
  let saved = try_var!(b"UMASK");
  guard(saved, |saved| {
    if let Some(umask) = saved
      && var!(b"UMASK") != umask
      && let Ok(bits) = stat::mode_t::from_str_radix(&umask.to_str_lossy(), 8)
    {
      let _ = stat::umask(stat::Mode::from_bits_truncate(bits));
    }
  })
}

/// Descend into a new variable scope, without using a new argv
/// This is used for stuff like brace groups,
///
/// The `local` builtin uses this scope to store its variables.
/// The `defer` builtin registers commands to run when this drops.
pub(crate) fn shared_scope_guard() -> impl Drop {
  Shed::vars_mut(|v| v.descend(None));
  guard((), guard_drop)
}

// ============================================================================
// VarCtxGuard - RAII variable context cleanup
// ============================================================================

pub(crate) fn var_ctx_guard(
  vars: HashSet<ShStr>,
) -> ScopeGuard<HashSet<ShStr>, impl FnOnce(HashSet<ShStr>)> {
  guard(vars, |vars| {
    Shed::vars_mut(|v| {
      for var in &vars {
        v.unset_var(var).ok();
      }
    });
  })
}

/// Snapshot and restore the variables used in prefix assignment
pub(crate) fn prefix_assign_guard(tree: &Ast, assignments: &[NodeId]) -> impl Drop {
  let saved: Vec<(ShStr, Option<Var>)> = assignments
    .iter()
    .filter_map(|a| match &tree[*a].class {
      NdRule::Assignment { var, .. } => {
        // An indexed assignment (`arr[i]=v`) touches the whole array variable,
        // so snapshot/restore under the base name.
        let name = params::parse_arr_bracket(tree[*var].slice().as_bytes())
          .map_or_else(|| tree[*var].slice(), |(base, _)| base);
        Some(name)
      }
      _ => None,
    })
    .map(|name| {
      let prior = Shed::vars(|v| v.try_get_var_meta(&name));
      (name, prior)
    })
    .collect();

  guard(saved, |saved| {
    Shed::vars_mut(|v| {
      for (name, prior) in saved {
        match prior {
          Some(var) => {
            v.set_var(&name, var.kind().clone(), VarFlags::empty()).ok();
            if !var.flags().contains(VarFlags::EXPORT) {
              v.unexport_var(&name);
            }
          }
          // Didn't exist before the prefix assignment → remove what it created.
          None => {
            v.unset_var(&name).ok();
          }
        }
      }
    });
  })
}

// ============================================================================
// RedirGuard - RAII I/O redirection restoration
// ============================================================================
