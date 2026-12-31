type Marker = char;

#[cfg(test)]
pub(crate) fn is_marker(c: Marker) -> bool {
  ('\u{fdd0}'..='\u{fdef}').contains(&c)
}

// Help command formatting markers
pub(crate) const TAG: Marker = '\u{fddb}';
pub(crate) const REFERENCE: Marker = '\u{fddc}';
pub(crate) const HEADER: Marker = '\u{fddd}';
pub(crate) const CODE: Marker = '\u{fdde}';
/// angle brackets
pub(crate) const KEYWORD_1: Marker = '\u{fddf}';
/// square brackets
pub(crate) const KEYWORD_2: Marker = '\u{fde0}';

/// Reset to default styling for help/syntax highlighting.
pub(crate) const RESET: Marker = '\u{fdda}';

/// Stands in for the brace-expansion segment being completed, so the
/// surrounding word can be expanded and the match reverse-mapped back onto
/// that one segment. A noncharacter, so it cannot occur in a real filename.
pub(crate) const COMPLETION_HOLE: Marker = '\u{fdd1}';

#[cfg(test)]
pub(crate) fn strip_markers(str: &str) -> String {
  let mut out = str.to_string();
  out.retain(|c| !is_marker(c));
  out
}

#[cfg(test)]
mod tests {
  use super::*;

  // Regression: is_marker used to claim all of U+E000..U+EFFF as
  // markers, which collided with the Private Use Area characters
  // that fonts legitimately assign to powerline glyphs, nerd font
  // icons, and so on. Strip_markers nuked them out of user strings.
  // Now markers live in the Unicode noncharacter range
  // (U+FDD0..U+FDEF), which is guaranteed never to appear in real
  // text.

  #[test]
  fn powerline_glyph_survives_strip() {
    let powerline = "\u{e0b0}";
    let stripped  = strip_markers(powerline);
    assert_eq!(stripped, powerline);
  }

  #[test]
  fn nerd_font_icon_survives_strip() {
    let nerd_font = "\u{f0226}";
    let stripped  = strip_markers(nerd_font);
    assert_eq!(stripped, nerd_font);
  }

  #[test]
  fn apple_logo_survives_strip() {
    let apple_logo = "\u{f8ff}";
    let stripped   = strip_markers(apple_logo);
    assert_eq!(stripped, apple_logo);
  }
}
