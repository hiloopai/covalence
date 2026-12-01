//! Licence detection for COLORE files (lane d).
//!
//! A file is vendorable exactly when its header comment states the Creative Commons
//! Attribution-ShareAlike 4.0 licence. COLORE's headers read (line breaks and `*` gutters vary):
//!
//! ```text
//! /*******************************************************************************
//!  * Copyright (c) University of Toronto and others. All rights reserved.
//!  * The content of this file is licensed under the Creative Commons Attribution-
//!  * ShareAlike 4.0 Unported license. The legal text of this license can be
//!  * found at http://creativecommons.org/licenses/by-sa/4.0/legalcode.
//!  *
//!  * Contributors:
//!  *    Michael Gruninger - initial implementation
//!  *******************************************************************************/
//! ```
//!
//! Detection normalizes whitespace and `*` gutters, then requires both "Creative Commons
//! Attribution-ShareAlike 4.0" and the `by-sa/4.0` legal-code URL. Anything else is `None`.
//!
//! The header is the run of comments before the first non-comment token; a licence statement
//! further down a file does not count. Matching is case-insensitive and tolerates the variants
//! seen at the pinned commit: CRLF line ends, tab or space gutters, a missing full stop
//! (`licenseThe legal text`, `othersAll rights reserved`), and the find-and-replace accident in
//! `psl_occtree/earlier_occtree.clif` (`The arboreal text … by-sa/4.0/arborealcode`), whose
//! licence name and `by-sa/4.0` URL are intact. A stray backquote before the header
//! (`between/c_set_between.clif`) and `cl-comment` forms before it
//! (`multidim_mereotopology_codi/codi_sum_updown_all-modules.clif`) are skipped.

use serde::{Deserialize, Serialize};

/// SPDX identifier recorded for vendored files.
pub const CC_BY_SA_4_0: &str = "CC-BY-SA-4.0";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum Licence {
    /// The header states CC BY-SA 4.0.
    CcBySa40,
    /// No licence statement found.
    None,
}

impl Licence {
    /// The SPDX identifier recorded in the manifest, if any.
    pub fn spdx(&self) -> Option<&'static str> {
        match self {
            Licence::CcBySa40 => Some(CC_BY_SA_4_0),
            Licence::None => None,
        }
    }
}

/// Attribution read from the header.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attribution {
    /// The copyright statement, e.g. "Copyright (c) University of Toronto and others. All
    /// rights reserved.", with gutters removed and continuation lines joined by one space.
    pub copyright: Option<String>,
    /// Contributor lines, verbatim apart from the comment gutter.
    pub contributors: Vec<String>,
}

/// Skip a leading `(cl-comment '…')` form (quoted string with `\` escapes), if there is one.
fn skip_cl_comment(src: &str) -> Option<&str> {
    let rest = src.strip_prefix("(cl-comment")?.trim_start();
    let body = rest.strip_prefix('\'')?;
    let mut escaped = false;
    for (i, c) in body.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '\'' => return body[i + 1..].trim_start().strip_prefix(')'),
            _ => {}
        }
    }
    None
}

/// The header: the block comments (`/* … */`) and line comments (`// …`) that precede the first
/// top-level form other than `(cl-comment '…')`, in order. Stray characters outside any form
/// (a leading backquote in `between/c_set_between.clif`) are skipped, and so are `cl-comment`
/// forms before the licence block (`multidim_mereotopology_codi/codi_sum_updown_all-modules.clif`).
fn header(src: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = src.strip_prefix('\u{feff}').unwrap_or(src);
    loop {
        rest = rest.trim_start();
        if let Some(after) = skip_cl_comment(rest) {
            rest = after;
        } else if rest.starts_with('(') {
            break;
        } else if let Some(body) = rest.strip_prefix("/*") {
            match body.find("*/") {
                Some(end) => {
                    out.push(&body[..end]);
                    rest = &body[end + 2..];
                }
                None => {
                    // Unterminated comment: the rest of the file is the comment.
                    out.push(body);
                    break;
                }
            }
        } else if let Some(body) = rest.strip_prefix("//") {
            let end = body.find('\n').unwrap_or(body.len());
            out.push(&body[..end]);
            rest = &body[end..];
        } else {
            // A stray character outside any form, or the end of the file.
            let mut chars = rest.chars();
            if chars.next().is_none() {
                break;
            }
            rest = chars.as_str();
        }
    }
    out
}

/// One header line without its comment gutter: leading and trailing whitespace, `*` and `/`
/// are removed (`" *    Michael Gruninger - initial implementation ****/"` becomes
/// `"Michael Gruninger - initial implementation"`).
fn strip_gutter(line: &str) -> &str {
    let gutter = |c: char| c.is_whitespace() || c == '*' || c == '/';
    line.trim_start_matches(gutter).trim_end_matches(gutter)
}

/// The header as one lower-case line for matching: gutters removed, lines joined, whitespace
/// collapsed to one space, and whitespace after a hyphen dropped (so `Attribution-` at the end of
/// one line and `ShareAlike` at the start of the next read `attribution-sharealike`).
fn normalized_header(src: &str) -> String {
    let mut out = String::new();
    for comment in header(src) {
        for word in comment
            .lines()
            .map(strip_gutter)
            .flat_map(str::split_whitespace)
        {
            if !out.is_empty() && !out.ends_with('-') {
                out.push(' ');
            }
            out.push_str(word);
        }
    }
    out.to_lowercase()
}

/// Classify a file's licence from its source text.
pub fn detect(src: &str) -> Licence {
    let h = normalized_header(src);
    if h.contains("creative commons attribution-sharealike 4.0")
        && h.contains("creativecommons.org/licenses/by-sa/4.0")
    {
        Licence::CcBySa40
    } else {
        Licence::None
    }
}

/// Read the copyright and contributors from the header.
///
/// The copyright statement runs from the first header line starting with "Copyright" up to (not
/// including) the first empty line or line mentioning the licence or the contributors.
/// Contributors are the first paragraph (run of non-empty lines) after a line starting with
/// "Contributors:", including any text after the colon on that line; later paragraphs of the
/// comment (notes such as "The original proof used the following as imports: …") are not
/// contributors.
pub fn attribution(src: &str) -> Attribution {
    let mut attr = Attribution::default();
    for comment in header(src) {
        let lines: Vec<&str> = comment.lines().map(strip_gutter).collect();
        if attr.copyright.is_none()
            && let Some(start) = lines.iter().position(|l| l.starts_with("Copyright"))
        {
            let mut parts = vec![lines[start]];
            for l in &lines[start + 1..] {
                let lower = l.to_lowercase();
                if l.is_empty() || lower.contains("license") || lower.starts_with("contributors") {
                    break;
                }
                parts.push(l);
            }
            attr.copyright = Some(parts.join(" "));
        }
        if attr.contributors.is_empty()
            && let Some(start) = lines.iter().position(|l| l.starts_with("Contributors:"))
        {
            let first = lines[start]["Contributors:".len()..].trim();
            attr.contributors = std::iter::once(first)
                .chain(lines[start + 1..].iter().copied())
                .skip_while(|l| l.is_empty())
                .take_while(|l| !l.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    attr
}

#[cfg(test)]
mod tests {
    use super::*;

    const STANDARD: &str =
        "/*******************************************************************************
 * Copyright (c) University of Toronto and others. All rights reserved.
 * The content of this file is licensed under the Creative Commons Attribution-
 * ShareAlike 4.0 Unported license. The legal text of this license can be
 * found at http://creativecommons.org/licenses/by-sa/4.0/legalcode.
 *
 * Contributors:
 *    Michael Gruninger - initial implementation
 *******************************************************************************/

(cl-text http://colore.oor.net/x.clif (forall (x) (= x x)))
";

    #[test]
    fn standard_header() {
        assert_eq!(detect(STANDARD), Licence::CcBySa40);
        assert_eq!(
            attribution(STANDARD),
            Attribution {
                copyright: Some(
                    "Copyright (c) University of Toronto and others. All rights reserved.".into()
                ),
                contributors: vec!["Michael Gruninger - initial implementation".into()],
            }
        );
    }

    #[test]
    fn crlf_and_tab_gutters() {
        let src = STANDARD.replace('\n', "\r\n").replace(" *    ", " *\t");
        assert_eq!(detect(&src), Licence::CcBySa40);
        assert_eq!(
            attribution(&src).contributors,
            vec!["Michael Gruninger - initial implementation".to_owned()]
        );
    }

    #[test]
    fn different_line_breaks() {
        let src = "/*
 * Copyright (c) University of Toronto, University of Maine and others.
 * All rights reserved.
 * The content of this file is licensed under the Creative
 * Commons Attribution-ShareAlike 4.0 Unported license. The legal text of this license can be found at
 * http://creativecommons.org/licenses/by-sa/4.0/legalcode.
 *
 * Contributors:
 *    Torsten Hahmann - initial implementation *****************/
(cl-text t)";
        assert_eq!(detect(src), Licence::CcBySa40);
        let a = attribution(src);
        assert_eq!(
            a.copyright.as_deref(),
            Some(
                "Copyright (c) University of Toronto, University of Maine and others. \
                 All rights reserved."
            )
        );
        assert_eq!(
            a.contributors,
            vec!["Torsten Hahmann - initial implementation".to_owned()]
        );
    }

    #[test]
    fn missing_full_stops() {
        // ontologies/lode/lode.clif and others.
        let src = "/*******************************************************************************
 * Copyright (c) University of Toronto and othersAll rights reserved
 * The content of this file is licensed under the Creative Commons Attribution-
 * ShareAlike 4.0 Unported licenseThe legal text of this license can be
 * found at http://creativecommons.org/licenses/by-sa/4.0/legalcode.
 *
 * lode.owl.clif
 *******************************************************************************/
(cl-text t)";
        assert_eq!(detect(src), Licence::CcBySa40);
        let a = attribution(src);
        assert_eq!(
            a.copyright.as_deref(),
            Some("Copyright (c) University of Toronto and othersAll rights reserved")
        );
        assert!(a.contributors.is_empty());
    }

    #[test]
    fn arboreal_typo() {
        // ontologies/psl_occtree/earlier_occtree.clif: a find-and-replace of "legal" with
        // "arboreal" mangled the header; the licence name and by-sa/4.0 URL are intact.
        let src = STANDARD
            .replace("The legal text", "The arboreal text")
            .replace("4.0/legalcode", "4.0/arborealcode");
        assert_eq!(detect(&src), Licence::CcBySa40);
    }

    #[test]
    fn no_header() {
        assert_eq!(detect("(cl-text t (forall (x) (P x)))"), Licence::None);
        assert_eq!(attribution("(cl-text t)"), Attribution::default());
        assert_eq!(detect(""), Licence::None);
    }

    #[test]
    fn licence_outside_header_does_not_count() {
        let src = "(cl-text t)
/* licensed under the Creative Commons Attribution-ShareAlike 4.0
   http://creativecommons.org/licenses/by-sa/4.0/legalcode */";
        assert_eq!(detect(src), Licence::None);
    }

    #[test]
    fn name_without_url_or_other_version() {
        let no_url = STANDARD.replace(
            "http://creativecommons.org/licenses/by-sa/4.0/legalcode",
            "",
        );
        assert_eq!(detect(&no_url), Licence::None);
        let v3 = STANDARD.replace("4.0", "3.0");
        assert_eq!(detect(&v3), Licence::None);
        let by_only = STANDARD.replace("Attribution-\n * ShareAlike", "Attribution");
        assert_eq!(detect(&by_only), Licence::None);
    }

    #[test]
    fn header_after_other_comments() {
        let src = format!("// generated\n\n{STANDARD}");
        assert_eq!(detect(&src), Licence::CcBySa40);
        let banner = STANDARD.replacen("/****", "/* banner */\n/****", 1);
        assert_eq!(detect(&banner), Licence::CcBySa40);
    }

    #[test]
    fn contributors_stop_at_paragraph_break() {
        let src = STANDARD.replace(
            " *    Michael Gruninger - initial implementation\n",
            " *    Michael Gruninger - initial implementation\n *    Carmen Chui\n * \n \
             * The original proof used the following as imports:\n * (cl-imports x)\n",
        );
        assert_eq!(
            attribution(&src).contributors,
            ["Michael Gruninger - initial implementation", "Carmen Chui"]
        );
    }

    #[test]
    fn stray_backquote_before_header() {
        // ontologies/between/c_set_between.clif starts with "`\t/****".
        let src = format!("`\t{STANDARD}");
        assert_eq!(detect(&src), Licence::CcBySa40);
        assert_eq!(attribution(&src), attribution(STANDARD));
    }

    #[test]
    fn cl_comment_before_header() {
        // codi_sum_updown_all-modules.clif opens with a cl-comment, then the licence block.
        let src = format!("(cl-comment 'all axioms \\' in one file')\n\n{STANDARD}");
        assert_eq!(detect(&src), Licence::CcBySa40);
        // A licence block after the first real form is not a header.
        let late = format!("(cl-text t)\n{STANDARD}");
        assert_eq!(detect(&late), Licence::None);
    }
}
