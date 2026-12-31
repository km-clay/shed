use bstr::ByteSlice;

use crate::{
  eval::lex::Span,
  expand::{stream::SegStream, var},
  match_loop,
  state::vars::ShStr,
  util::{
    self,
    strops::{ByteCursor, QuoteState, SliceCursor},
  },
  varstr,
};

/// Check if a string contains valid brace expansion patterns.
/// Returns true if there's a valid {a,b} or {1..5} pattern at the outermost
/// level.
fn has_braces(span: Option<Span>, s: &[u8]) -> bool {
  if !s.contains(&b'{') {
    return false;
  }
  let s = var::expand_raw(span, &mut SegStream::from_slice(s).cursor())
    .map_or_else(|_| ShStr::from(s), |sg| sg.content());
  let mut bytes           = SliceCursor::new(&s);
  let mut depth           = 0;
  let mut found_open      = false;
  let mut has_comma       = false;
  let mut has_range       = false;
  let mut qt_state        = QuoteState::default();
  let mut last_was_dollar = false;

  match_loop!(bytes.next_byte() => b, {
    b'\\' => bytes.bump(),
    b'\'' | b'"' => { qt_state.toggle_from(b); },
    b'$' if qt_state.outside() => {
      last_was_dollar = true;
    }
    b'{' if qt_state.outside() && !last_was_dollar => {
      if depth == 0 {
        found_open = true;
        has_comma = false;
        has_range = false;
      }
      depth += 1;
    }
    b'}' if qt_state.outside() && depth > 0 => {
      depth -= 1;
      if depth == 0 && found_open && (has_comma || has_range) {
        return true;
      }
    }
    b',' if qt_state.outside() && depth == 1 => {
      has_comma = true;
    }
    b'.' if qt_state.outside() && depth == 1 && bytes.bump_if_eq(b'.') => {
      has_range = true;
    }
    _ => {}
  });
  false
}

/// Expand braces in a string, zsh-style: one level per call, loop until  done.
/// Returns a Vec of expanded strings.
pub(super) fn expand_braces_full(span: Option<Span>, input: &[u8]) -> Vec<ShStr> {
  if !input.contains(&b'{') {
    return vec![input.into()];
  }
  let mut results = vec![ShStr::from(input)];

  // Keep expanding until no results contain braces
  loop {
    let mut any_expanded = false;
    let mut new_results  = Vec::new();

    for word in results {
      if has_braces(span, &word) {
        let expanded = expand_one_brace(&word);
        if expanded.len() > 1 || expanded.first() != Some(&word) {
          any_expanded = true;
        }
        new_results.extend(expanded);
      } else {
        new_results.push(word);
      }
    }

    results = new_results;
    if !any_expanded {
      break;
    }
  }

  results
}

fn concat_parts(prefix: &ShStr, part: &ShStr, suffix: &ShStr) -> ShStr {
  let mut result = Vec::with_capacity(prefix.len() + part.len() + suffix.len());
  result.extend_from_slice(prefix.as_bytes());
  result.extend_from_slice(part.as_bytes());
  result.extend_from_slice(suffix.as_bytes());
  ShStr::from(result)
}

#[expect(clippy::doc_link_with_quotes)]
/// Expand the first (outermost) brace expression in a word.
/// "pre{a,b}post" -> ["preapost", "prebpost"]
/// "pre{1..3}post" -> ["pre1post", "pre2post", "pre3post"]
fn expand_one_brace(word: &[u8]) -> Vec<ShStr> {
  let Some((prefix, inner, suffix)) = get_brace_parts(word) else {
    return vec![word.into()]; // No valid braces
  };

  // Split the inner content on top-level commas, or expand as range
  let parts = split_brace_inner(&inner);

  // If we got back a single part with no expansion, treat as literal
  if parts.len() == 1 && inner == parts[0] {
    // Check if it's a range
    if let Some(range_parts) = try_expand_range(inner.as_bytes()) {
      return range_parts
        .into_iter()
        .map(|p| concat_parts(&prefix, &p, &suffix))
        .collect();
    }
    // Not a valid brace expression, return as-is with literal braces
    return vec![concat_parts(&prefix, &inner, &suffix)];
  }

  parts
    .into_iter()
    .map(|p| ShStr::from_slices([&prefix, &p, &suffix].iter()))
    .collect()
}

/// Extract prefix, inner, and suffix from a brace expression.
/// "pre{a,b}post" -> Some(("pre", "a,b", "post"))
fn get_brace_parts(word: &[u8]) -> Option<(ShStr, ShStr, ShStr)> {
  let mut bytes    = word.iter().copied().peekable();
  let mut prefix   = util::scratch_buf();
  let mut qt_state = QuoteState::default();

  // Find the opening brace
  match_loop!(bytes.next() => ch, {
    b'\\' => {
      prefix.push(ch);
      if let Some(next) = bytes.next() {
        prefix.push(next);
      }
    }
    b'\'' => {
      qt_state.toggle_single();
      prefix.push(ch);
    }
    b'"' => {
      qt_state.toggle_double();
      prefix.push(ch);
    }
    b'{' if qt_state.outside() => {
      break;
    }
    _ => prefix.push(ch),
  });

  // Find matching closing brace
  let mut depth = 1;
  let mut inner = util::scratch_buf();
  qt_state = QuoteState::default();

  match_loop!(bytes.next() => ch, {
    b'\\' => {
      inner.push(ch);
      if let Some(next) = bytes.next() {
        inner.push(next);
      }
    }
    b'\'' => {
      qt_state.toggle_single();
      inner.push(ch);
    }
    b'"' => {
      qt_state.toggle_double();
      inner.push(ch);
    }
    b'{' if qt_state.outside() => {
      depth += 1;
      inner.push(ch);
    }
    b'}' if qt_state.outside() => {
      depth -= 1;
      if depth == 0 {
        break;
      }
      inner.push(ch);
    }
    _ => inner.push(ch),
  });

  if depth != 0 {
    return None; // Unbalanced braces
  }

  // Collect suffix
  let suffix: ShStr = bytes.collect::<Vec<_>>().into();

  Some((prefix.as_slice().into(), inner.as_slice().into(), suffix))
}

#[expect(clippy::doc_link_with_quotes)]
/// Split brace inner content on top-level commas.
/// "a,b,c" -> ["a", "b", "c"]
/// "a,{b,c},d" -> ["a", "{b,c}", "d"]
fn split_brace_inner(inner: &[u8]) -> Vec<ShStr> {
  let mut parts    = Vec::new();
  let mut current  = util::scratch_buf();
  let mut bytes    = inner.iter().copied().peekable();
  let mut depth    = 0;
  let mut qt_state = QuoteState::default();

  match_loop!(bytes.next() => byte, {
    b'\\' => {
      current.push(byte);
      if let Some(next) = bytes.next() {
        current.push(next);
      }
    }
    b'\'' => {
      qt_state.toggle_single();
      current.push(byte);
    }
    b'"' => {
      qt_state.toggle_double();
      current.push(byte);
    }
    b'{' if qt_state.outside() => {
      depth += 1;
      current.push(byte);
    }
    b'}' if qt_state.outside() => {
      depth -= 1;
      current.push(byte);
    }
    b',' if qt_state.outside() && depth == 0 => {
      parts.push(std::mem::take(&mut current).into());
    }
    _ => current.push(byte),
  });

  parts.push(current.into());
  parts
}

/// Try to expand a range like "1..5" or "a..z" or "1..10..2"
fn try_expand_range(inner: &[u8]) -> Option<Vec<ShStr>> {
  // Look for ".." pattern
  let parts: Vec<&[u8]> = inner.split_str("..").collect();

  match parts.len() {
    2 => {
      let start = parts[0];
      let end   = parts[1];
      expand_range(start, end, 1)
    }
    3 => {
      let start     = parts[0];
      let end       = parts[1];
      let step: i32 = util::parse_bytes(parts[2])?;
      if step == 0 {
        return None;
      }
      expand_range(start, end, step.unsigned_abs() as usize)
    }
    _ => None,
  }
}

fn expand_range(start: &[u8], end: &[u8], step: usize) -> Option<Vec<ShStr>> {
  // Try character range first
  if is_alpha_range_bound(start) && is_alpha_range_bound(end) {
    let start_char = start.chars().next()? as u8;
    let end_char   = end.chars().next()? as u8;
    let reverse    = end_char < start_char;

    let (lo, hi) = if reverse {
      (end_char, start_char)
    } else {
      (start_char, end_char)
    };

    let chars: Vec<ShStr> = (lo..=hi)
      .step_by(step)
      .map(|c| ([c].as_slice()).into())
      .collect();

    return Some(if reverse {
      chars.into_iter().rev().collect()
    } else {
      chars
    });
  }

  // Try numeric range
  if is_numeric_range_bound(start) && is_numeric_range_bound(end) {
    let start_num: i32 = util::parse_bytes(start)?;
    let end_num  : i32 = util::parse_bytes(end)?;
    let reverse        = end_num < start_num;

    // Handle zero-padding
    let pad_width      = start.len().max(end.len());
    let needs_padding  = start.starts_with(b"0") || end.starts_with(b"0");

    let (lo, hi) = if reverse {
      (end_num, start_num)
    } else {
      (start_num, end_num)
    };

    let nums: Vec<ShStr> = (lo..=hi)
      .step_by(step)
      .map(|n| {
        if needs_padding {
          varstr!("{n:0>pad_width$}")
        } else {
          varstr!("{n}")
        }
      })
      .collect();

    return Some(if reverse {
      nums.into_iter().rev().collect()
    } else {
      nums
    });
  }

  None
}

fn is_alpha_range_bound(word: &[u8]) -> bool {
  word.len() == 1 && word.iter().all(u8::is_ascii_alphabetic)
}

fn is_numeric_range_bound(word: &[u8]) -> bool {
  !word.is_empty() && word.iter().all(u8::is_ascii_digit)
}

#[cfg(test)]
mod tests {
  use super::*;

  // ===================== has_braces =====================
  fn has_braces(s: &str) -> bool {
    super::has_braces(None, s.as_bytes())
  }

  #[test]
  fn has_braces_simple_comma() {
    assert!(has_braces("{a,b,c}"));
  }

  #[test]
  fn has_braces_range() {
    assert!(has_braces("{1..5}"));
  }

  #[test]
  fn has_braces_no_braces() {
    assert!(!has_braces("hello"));
  }

  #[test]
  fn has_braces_single_item() {
    assert!(!has_braces("{hello}"));
  }

  #[test]
  fn has_braces_with_prefix_suffix() {
    assert!(has_braces("pre{a,b}post"));
  }

  #[test]
  fn has_braces_nested() {
    assert!(has_braces("{a,{b,c}}"));
  }

  #[test]
  fn has_braces_quoted_single() {
    assert!(!has_braces("'{a,b}'"));
  }

  #[test]
  fn has_braces_quoted_double() {
    assert!(!has_braces("\"{a,b}\""));
  }

  #[test]
  fn has_braces_escaped() {
    assert!(!has_braces("\\{a,b\\}"));
  }

  // ===================== split_brace_inner =====================

  #[test]
  fn split_inner_simple() {
    assert_eq!(split_brace_inner(b"a,b,c"), vec!["a", "b", "c"]);
  }

  #[test]
  fn split_inner_nested_braces() {
    assert_eq!(split_brace_inner(b"a,{b,c},d"), vec!["a", "{b,c}", "d"]);
  }

  #[test]
  fn split_inner_no_comma() {
    assert_eq!(split_brace_inner(b"abc"), vec!["abc"]);
  }

  #[test]
  fn split_inner_empty_parts() {
    assert_eq!(split_brace_inner(b",a,"), vec!["", "a", ""]);
  }

  // ===================== try_expand_range / expand_range =====================

  fn try_expand_range(s: &str) -> Option<Vec<ShStr>> {
    super::try_expand_range(s.as_bytes())
  }
  #[test]
  fn range_numeric() {
    assert_eq!(
      try_expand_range("1..5").unwrap(),
      vec!["1", "2", "3", "4", "5"]
    );
  }

  #[test]
  fn range_alpha() {
    assert_eq!(
      try_expand_range("a..e").unwrap(),
      vec!["a", "b", "c", "d", "e"]
    );
  }

  #[test]
  fn range_with_step() {
    assert_eq!(
      try_expand_range("1..10..2").unwrap(),
      vec!["1", "3", "5", "7", "9"]
    );
  }

  #[test]
  fn range_reverse_numeric() {
    assert_eq!(
      try_expand_range("5..1").unwrap(),
      vec!["5", "4", "3", "2", "1"]
    );
  }

  #[test]
  fn range_reverse_alpha() {
    assert_eq!(
      try_expand_range("e..a").unwrap(),
      vec!["e", "d", "c", "b", "a"]
    );
  }

  #[test]
  fn range_zero_padded() {
    assert_eq!(
      try_expand_range("01..05").unwrap(),
      vec!["01", "02", "03", "04", "05"]
    );
  }

  #[test]
  fn range_invalid() {
    assert!(try_expand_range("abc").is_none());
  }

  #[test]
  fn range_zero_step() {
    assert!(try_expand_range("1..5..0").is_none());
  }

  #[test]
  fn range_single_char() {
    assert_eq!(expand_range(b"a", b"a", 1).unwrap(), vec!["a"]);
  }

  // ===================== expand_braces_full =====================

  #[test]
  fn braces_simple_list() {
    assert_eq!(expand_braces_full(None, b"{a,b,c}"), vec!["a", "b", "c"]);
  }

  #[test]
  fn braces_with_prefix_suffix() {
    assert_eq!(
      expand_braces_full(None, b"pre{a,b}post"),
      vec!["preapost", "prebpost"]
    );
  }

  #[test]
  fn braces_nested() {
    assert_eq!(expand_braces_full(None, b"{a,{b,c}}"), vec!["a", "b", "c"]);
  }

  #[test]
  fn braces_numeric_range() {
    assert_eq!(
      expand_braces_full(None, b"{1..5}"),
      vec!["1", "2", "3", "4", "5"]
    );
  }

  #[test]
  fn braces_range_with_step() {
    assert_eq!(
      expand_braces_full(None, b"{1..10..2}"),
      vec!["1", "3", "5", "7", "9"]
    );
  }

  #[test]
  fn braces_alpha_range() {
    assert_eq!(
      expand_braces_full(None, b"{a..f}"),
      vec!["a", "b", "c", "d", "e", "f"]
    );
  }

  #[test]
  fn braces_reverse_range() {
    assert_eq!(
      expand_braces_full(None, b"{5..1}"),
      vec!["5", "4", "3", "2", "1"]
    );
  }

  #[test]
  fn braces_reverse_alpha() {
    assert_eq!(
      expand_braces_full(None, b"{z..v}"),
      vec!["z", "y", "x", "w", "v"]
    );
  }

  #[test]
  fn braces_zero_padded() {
    assert_eq!(
      expand_braces_full(None, b"{01..05}"),
      vec!["01", "02", "03", "04", "05"]
    );
  }

  #[test]
  fn braces_no_expansion() {
    assert_eq!(expand_braces_full(None, b"hello"), vec!["hello"]);
  }

  #[test]
  fn braces_multiple_groups() {
    assert_eq!(
      expand_braces_full(None, b"{a,b}{1,2}"),
      vec!["a1", "a2", "b1", "b2"]
    );
  }

  #[test]
  fn braces_empty_element() {
    let result = expand_braces_full(None, b"pre{,a}post");
    assert_eq!(result, vec!["prepost", "preapost"]);
  }

  #[test]
  fn braces_cursed() {
    let result = expand_braces_full(None, b"foo{a,{1,2,3,{1..4},5},c}{5..1}bar");
    assert_eq!(
      result,
      vec![
        "fooa5bar", "fooa4bar", "fooa3bar", "fooa2bar", "fooa1bar", "foo15bar", "foo14bar",
        "foo13bar", "foo12bar", "foo11bar", "foo25bar", "foo24bar", "foo23bar", "foo22bar",
        "foo21bar", "foo35bar", "foo34bar", "foo33bar", "foo32bar", "foo31bar", "foo15bar",
        "foo14bar", "foo13bar", "foo12bar", "foo11bar", "foo25bar", "foo24bar", "foo23bar",
        "foo22bar", "foo21bar", "foo35bar", "foo34bar", "foo33bar", "foo32bar", "foo31bar",
        "foo45bar", "foo44bar", "foo43bar", "foo42bar", "foo41bar", "foo55bar", "foo54bar",
        "foo53bar", "foo52bar", "foo51bar", "fooc5bar", "fooc4bar", "fooc3bar", "fooc2bar",
        "fooc1bar",
      ]
    );
  }
}

#[cfg(test)]
mod end_to_end {
  // The engine tests above cover `expand_braces_full` directly. These drive
  // whole commands, where a brace word has to survive as several words rather
  // than one: `printf` shows the argument count, `for` the iteration count,
  // array literals the element count.
  crate::test_input! {
    printf_gets_one_arg_per_alternative : r#"printf '[%s]' foo{biz,baz,buz}bar"#
      => "[foobizbar][foobazbar][foobuzbar]";
    printf_gets_each_range_bound        : r#"printf '[%s]' {1..4}"#        => "[1][2][3][4]";
    printf_gets_each_nested_alternative : r#"printf '[%s]' {a,{b,c}}"#     => "[a][b][c]";
    printf_multiplies_adjacent_braces   : r#"printf '[%s]' {a,b}{1,2}"#    => "[a1][a2][b1][b2]";
    printf_expands_both_groups          : r#"printf '[%s]' pre{a,b}post{x,y}"#
      => "[preapostx][preaposty][prebpostx][prebposty]";

    for_iterates_once_per_alternative   : r#"for x in foo{a,b}bar; do printf '[%s]' "$x"; done"#
      => "[fooabar][foobbar]";
    array_literal_gets_one_element_each : r#"d=( foo{a,b}bar ); printf '[%s]' "${d[@]}""#
      => "[fooabar][foobbar]";
    array_literal_counts_alternatives   : r#"d=( {1..5} ); printf '%s' "${#d}""#   => "5";
    // The array body is re-lexed as a word list, so a leading `{` is a brace
    // word and not a brace group (it used to be "Unclosed brace group").
    array_literal_leading_brace         : r#"d=( {1,2} ); printf '[%s]' "${d[@]}""#
      => "[1][2]";
    array_literal_two_brace_groups      : r#"d=( {1,2} {3,4} ); printf '[%s]' "${d[@]}""#
      => "[1][2][3][4]";
    array_literal_leading_crossproduct  : r#"d=( {a,b}{1,2} ); printf '[%s]' "${d[@]}""#
      => "[a1][a2][b1][b2]";
    builtin_args_are_separate_words     : r#"push e foo{a,b}bar; printf '[%s]' "${e[@]}""#
      => "[fooabar][foobbar]";

    // Quoting, escaping and a comma-less brace all suppress expansion, so the
    // word stays single and literal.
    quoted_brace_is_literal             : r#"printf '[%s]' "foo{a,b}bar""#  => "[foo{{a,b}}bar]";
    escaped_brace_is_literal            : r#"printf '[%s]' foo\{a,b\}bar"#  => "[foo{{a,b}}bar]";
    comma_less_brace_is_literal         : r#"printf '[%s]' foo{bar}baz"#    => "[foo{{bar}}baz]";

    // Assignment takes a single-word path, so the RHS is not brace expanded
    // (matching bash, where `f=foo{a,b}bar` keeps the braces).
    scalar_assignment_keeps_braces      : r#"f=foo{a,b}bar; printf '[%s]' "$f""#
      => "[foo{{a,b}}bar]";
  }
}
