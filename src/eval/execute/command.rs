//! Execution of regular external commands
//!
//! This module handles the execution of regular external commands, including:
//! * setting up the environment
//! * handling redirections
//! * job table bookkeeping
//! * managing the resulting child processes.
//!
//! It also includes error handling for common execution errors such as command not found, permission denied, and exec format errors.

use std::{
  convert::Infallible,
  ffi::{CStr, CString},
  sync::Arc,
};

use nix::{
  errno::Errno,
  unistd::{self, ForkResult, Pid},
};

use crate::state::{ForkKind, thread};
use crate::{
  HashSet, autocmd, builtin,
  eval::parse::NdFlags,
  lifecycle,
  procio::{self, Sinks},
  sherr, signal, socket,
  state::{
    Shed, cmd,
    jobs::{ChildProc, StageThread},
    meta::MetaTab,
    params, shopt,
    terminal::Terminal,
    thread::StageResult,
    vars::ShStr,
  },
  util::{
    error::{ShErr, ShResult},
    guards, posix, with_status,
  },
};

use super::{AssignBehavior, Ast, NdRule, NodeId, classify};

/// Retry execution of a command, treating it as a `shed` script
///
/// This is used when an [`execve`](nix::unistd::execve) call returns `ENOEXEC`.
/// `ENOEXEC` is called when the specified file cannot be executed, if that's the case
/// then it could be a shell script with no shebang.
pub(crate) fn reexec_as_script(
  script: &CStr,
  args: &[CString],
  env: &[CString],
) -> nix::Result<Infallible> {
  if classify::is_binary_file(script) {
    return Err(Errno::ENOEXEC);
  }
  let     interp   = ShStr::from(std::env::current_exe().map_err(|_| Errno::ENOEXEC)?);
  let     interp   = interp.to_cstring_lossy();
  let mut new_args = vec![interp.clone(), script.to_owned()];

  new_args.extend(args.iter().skip(1).cloned());
  unistd::execve(&interp, &new_args, env)
}

impl super::Dispatcher {
  pub(super) fn exec_cmd(&mut self, tree: &Ast, cmd_id: NodeId) -> ShResult<()> {
    let cmd     = &tree[cmd_id];
    let context = &cmd.context;

    let NdRule::Command { assignments, argv } = &cmd.class else {
      unreachable!(
        "found node class '{:?}' in exec_cmd",
        cmd.class.as_nd_kind()
      )
    };
    let assign_behavior = if argv.is_empty() {
      AssignBehavior::Set
    } else {
      AssignBehavior::Export
    };

    if let AssignBehavior::Set = assign_behavior {
      let fork_ctx = Shed::meta_mut(MetaTab::take_fork);

      if fork_ctx {
        let _redir_forks = Shed::meta_mut(|m| m.enter_redir_fork(true));
        let child        = tree.break_off(cmd_id);
        let Some(root) = child.get_root() else {
          unreachable!()
        };
        return self.run_fork(b"", ForkKind::Command, tree, cmd_id, move |s| {
          super::catch_exit(|| s.exec_cmd(&child, root), super::exit_with);
        });
      }

      // argv is empty: a command with no command word. Perform any assignments
      // in the current shell, then apply any redirections.
      if !assignments.is_empty() {
        Shed::meta_mut(MetaTab::take_last_cmdsub_status);
        if let Err(e) = Self::set_assignments(tree, &tree[*assignments], assign_behavior) {
          Shed::set_status(1);
          e.print_error();
          return Ok(());
        }
      }
      match Sinks::try_apply_set(&tree[cmd.redirs].into(), false) {
        Ok(_) => {
          // command has only redirections: status 0 if it succeeded
          // then throw the guard away and return here

          if assignments.is_empty() {
            return with_status(0);
          }

          // keep status
          return Ok(());
        }
        Err(e) => return e.report_or_propagate(tree.span_for(cmd_id)),
      }
    }
    // argv is not empty. let's set this stuff here.
    let cmd_tk       = &tree[argv.get(0)];
    let cmd_name     = &cmd_tk.slice();
    let exec_path    = cmd::lookup_cmd(cmd_name);
    let no_fork      = cmd.flags.contains(NdFlags::NO_FORK);
    let _redir_forks = Shed::meta_mut(|m| m.enter_redir_fork(true));

    // POSIX 2.8.1: a redirection failure on an ordinary command is non-fatal
    let fatal =
      !Shed::term(Terminal::interactive) && builtin::is_special_builtin(cmd_name.as_bytes());
    let _guard = match Sinks::try_apply_set(&tree[cmd.redirs].into(), fatal) {
      Ok(g)  => g,
      Err(e) => return e.report_or_propagate(tree.span_for(cmd_id)),
    };

    let existing_pgid = self.job_stack.curr_job_mut().unwrap().pgid();
    let fg_job        = self.fg_job;
    let interactive   = Shed::term(Terminal::interactive);
    let expanded      = super::prepare_argv(&tree[*argv])?;

    if expanded.is_empty() {
      Shed::set_status(0);
      return Ok(());
    }

    let mut resolved_env = vec![];

    // Resolve prefix assignments in the parent. We set them in the child later.
    if !assignments.is_empty() {
      let assignments = &tree[*assignments];
      let _guard      = guards::prefix_assign_guard(tree, assignments);
      if let Err(e) = Self::set_assignments(tree, assignments, assign_behavior) {
        Shed::set_status(1);
        e.print_error();
        return Ok(());
      }
      let mut names: HashSet<ShStr> = HashSet::default();
      for id in assignments {
        let a = &tree[*id];
        if let NdRule::Assignment { var, .. } = &a.class {
          let name = tree[*var].span.slice();
          let raw  = name.as_bytes();

          let name: ShStr =
            params::parse_arr_bracket(raw).map_or_else(|| raw.into(), |(base, _)| base);

          if names.insert(name.clone()) {
            let Some(var) = Shed::vars(|v| v.try_get_var_meta(&name)) else {
              continue;
            };
            resolved_env.push((name, var));
          }
        }
      }
    }

    if !cmd.flags.contains(NdFlags::NO_TRACE) {
      shopt::xtrace_print(&expanded);
    }

    let child_logic = |pgid: Option<Pid>| -> ! {
      lifecycle::setup_child();

      if let Some(pgid) = pgid {
        let _ = unistd::setpgid(Pid::from_raw(0), pgid);
      } else if interactive {
        let _ = unistd::setpgid(Pid::from_raw(0), Pid::from_raw(0));
      }
      // Apply the values resolved in the parent above (already `EXPORT`-flagged),
      // so `get_envp` picks them up for `execve`. No expansion happens here.
      for (name, var) in &resolved_env {
        let _ = Shed::vars_mut(|v| v.set_var(name, var.kind().clone(), var.flags()));
      }
      let exec_args = super::ExecArgs::from_expanded(expanded.clone());

      if interactive || !no_fork {
        signal::reset_signals(fg_job);
      }

      // Materialize the virtual fd table onto real fds before exec, so the
      // command inherits the redirs/pipe ends the parent wired up instead of
      // stale fds. Internal fds are CLOEXEC and drop out at exec.
      if let Err(e) = Shed::sinks(|s| s.commit_redirects()) {
        ShErr::from(e).print_error();
        unsafe { nix::libc::_exit(1) };
      }

      let cmd     = &exec_args.cmd.0;
      let span    = exec_args.cmd.1;
      let cmd_raw = cmd.to_str().unwrap_or_default();

      let mut exec_file: Option<CString> = None;
      let Err(e) = if let Some(path) = exec_path {
        let     path   = ShStr::from(path);
        let     c_path = path.to_cstring_lossy();
        let mut envp   = exec_args.envp.to_vec();

        envp.retain(|e| !e.as_bytes().starts_with(b"_="));
        let path = ShStr::from([b"_=", path.as_bytes()].concat());
        envp.push(path.to_cstring_lossy());

        exec_file = Some(c_path.clone());
        unistd::execve(&c_path, &exec_args.argv, &envp)
      } else {
        log::warn!("command not found in cache: {cmd_raw}");
        posix::execvpe(cmd, &exec_args.argv, &exec_args.envp)
      };

      // execvpe only returns on error
      let print_error = |err: ShErr| {
        if interactive {
          // try reporting the error to the parent shell
          // if we are interactive, there should be a socket to post this to
          let request = socket::authorize(format_args!("post-error {err}"));
          if socket::send_to_socket(&request).is_ok() {
            return;
          }
        }

        // if that fails, or we are not in an interactive shell, just print it here
        err.print_error();
      };
      match e {
        Errno::ENOENT => {
          let suggestions = cmd::check_typo(cmd.as_bytes());

          let err = sherr!(NotFound @ span, "command not found")
            .with_context(tree[*context].iter())
            .with_suggestions(&suggestions);

          print_error(err);

          params::with_vars([("CMD".into(), cmd.to_str().unwrap_or_default())], || {
            autocmd!(OnCommandNotFound);
          });

          unsafe { nix::libc::_exit(127) };
        }
        Errno::EACCES => {
          let err =
            sherr!(BadPermission @ span, "permission denied").with_context(tree[*context].iter());
          print_error(err);

          unsafe { nix::libc::_exit(126) };
        }
        Errno::EISDIR => {
          let err = sherr!(ExecFail @ span, "is a directory").with_context(tree[*context].iter());
          print_error(err);
          unsafe { nix::libc::_exit(126) };
        }
        Errno::ENOEXEC => {
          if let Some(script) = &exec_file {
            let _ = reexec_as_script(script, &exec_args.argv, &exec_args.envp);
          }
          let err =
            sherr!(ExecFail @ span, "exec format error").with_context(tree[*context].iter());
          print_error(err);
          unsafe { nix::libc::_exit(126) };
        }
        _ => {
          let err = sherr!(Errno(e) @ span, "{e}").with_context(tree[*context].iter());
          print_error(err);
          unsafe { nix::libc::_exit(e as i32) }
        }
      }
    };

    if no_fork {
      child_logic(existing_pgid);
    }

    let cmd_span  = expanded.first().and_then(|w| w.span()).unwrap_or_default();
    let prev_mask = signal::block_exec_signals();
    let forked = match super::traced_fork(cmd_span, ForkKind::Command) {
      Ok(res) => res,
      Err(e) => {
        signal::restore_sigmask(&prev_mask);
        return Err(e);
      }
    };

    match forked {
      ForkResult::Child => child_logic(existing_pgid),
      ForkResult::Parent { child } => {
        signal::restore_sigmask(&prev_mask);

        let timer = self.take_timer();
        let job   = self.job_stack.curr_job_mut().unwrap();

        let child_pgid = if let Some(pgid) = existing_pgid {
          pgid
        } else if interactive {
          job.set_pgid(child);
          child
        } else {
          let pgrp = unistd::getpgrp();
          job.set_pgid(pgrp);
          pgrp
        };
        let child_proc = ChildProc::new(child, Some(cmd_name.as_bytes()), Some(child_pgid), timer);
        job.push_child(child_proc);
      }
    }

    Ok(())
  }

  pub(super) fn spawn_stage(
    &self,
    tree: &Ast,
    node: NodeId,
    mut sinks: Sinks,
  ) -> ShResult<StageThread> {
    let ast = Arc::new(tree.break_off(node));

    // we need weak pointers to the node's pipes
    // so that interrupts can properly close pipe fds
    // and send POLLHUP and stuff
    let channels: Vec<_> = [0, 1]
      .into_iter()
      .filter_map(|fd| sinks.get(fd).map(|arc| Arc::downgrade(&arc)))
      .collect();

    let spec                 = Shed::fork_spec(sinks, ast);
    let source               = self.source_name.clone();
    let (notif_rd, notif_wr) = procio::pipes_high_nonblocking()?;

    let handle = thread::spawn_thread(move || {
      let _notif = notif_wr; // give this to the thread.
      // when this drops, notif_rd will
      // be notified. this is the thread
      // version of getting SIGCHLD

      let ast    = Shed::install(spec);
      procio::arm_stage_var_writes();

      let     root = ast.get_root().unwrap();
      let mut d    = super::Dispatcher::new(source);
      d.job_stack.new_job();
      if let Err(e) = d.dispatch_node(&ast, root)
        && !e.is_flow_control()
      {
        e.print_error();
      }
      if let Some(job) = d.job_stack.finalize_job() {
        crate::state::jobs::dispatch_job(job, false, false).ok();
      }
      StageResult::new(Shed::get_status())
    });

    let cmd_name = tree.command_for(node).map(|tk| tk.slice());

    Ok(
      StageThread::new(handle)
        .with_name(cmd_name)
        .with_notif(notif_rd)
        .with_channels(channels),
    )
  }
}
