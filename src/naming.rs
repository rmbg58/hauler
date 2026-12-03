//! Turning a URL into a sensible file name.
//!
//! Lives outside the GUI so it can be tested without the `gui` feature: the one
//! rule that matters here is that GitHub's archive URLs end in a **git ref**, not
//! a file name, and taking the last path segment verbatim produced a file called
//! `main` with no extension that nothing could open.

/// Derive a file name from a URL so the common case needs one field only.
pub fn derive_output(url: &str) -> String {
    if url.starts_with("magnet:") {
        return String::new(); // torrents need a directory, ask for it explicitly
    }
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    let segs: Vec<&str> = no_query.split('/').filter(|s| !s.is_empty()).collect();

    if let Some(name) = github_archive_name(&segs) {
        return name;
    }

    let last = segs.last().copied().unwrap_or("");
    if last.is_empty() || last == "." {
        String::new()
    } else {
        last.to_string()
    }
}

/// Output name for a URL going through automatic `submit` routing.
///
/// A GitHub repository lands as a **directory** of files, so naming it
/// `photocraft-main.zip` would promise a single archive that is never written.
pub fn derive_submission_output(url: &str) -> String {
    if let Some(dir) = repo_dir_name(url) {
        return dir;
    }
    derive_output(url)
}

/// Directory name for a URL that routes to repo mode.
pub fn repo_dir_name(url: &str) -> Option<String> {
    let r = crate::repo::route(url)?;
    let name = match &r.git_ref {
        Some(x) if !x.is_empty() => format!("{}-{}", r.repo, x.replace('/', "-")),
        _ => r.repo.clone(),
    };
    if name.is_empty() { None } else { Some(name) }
}

/// `<repo>-<ref>.<ext>` for the two shapes of GitHub archive URL.
fn github_archive_name(segs: &[&str]) -> Option<String> {
    // codeload.github.com/<owner>/<repo>/<zip|tar.gz>/refs/<heads|tags>/<ref>
    if let Some(i) = segs.iter().position(|s| *s == "codeload.github.com") {
        let repo = *segs.get(i + 2)?;
        let fmt = *segs.get(i + 3)?;
        let refname = *segs.last()?;
        let ext = match fmt {
            "zip" => "zip",
            "tar.gz" | "tar" => "tar.gz",
            _ => return None,
        };
        return Some(format!("{repo}-{refname}.{ext}"));
    }
    // github.com/<owner>/<repo>/archive/refs/heads/<branch>.zip
    //
    // Indices are searched, not hardcoded: splitting on '/' leaves the scheme as
    // a segment, so "https://github.com/..." yields an extra leading "https:".
    if let Some(i) = segs.iter().position(|s| *s == "github.com") {
        let repo = *segs.get(i + 2)?;
        if segs.get(i + 3) == Some(&"archive") {
            let file = *segs.last()?;
            if file == repo {
                return None;
            }
            return Some(format!("{repo}-{file}"));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{derive_output, derive_submission_output};

    #[test]
    fn codeload_zip_uses_repo_and_branch() {
        // The reported bug: this used to yield "main".
        assert_eq!(
            derive_output("https://codeload.github.com/storytold/photocraft/zip/refs/heads/main"),
            "photocraft-main.zip"
        );
    }

    #[test]
    fn codeload_tar_gz_keeps_the_double_extension() {
        assert_eq!(
            derive_output("https://codeload.github.com/o/r/tar.gz/refs/tags/v1.2.3"),
            "r-v1.2.3.tar.gz"
        );
    }

    #[test]
    fn github_archive_url_is_not_double_prefixed() {
        assert_eq!(
            derive_output("https://github.com/o/photocraft/archive/refs/heads/main.zip"),
            "photocraft-main.zip"
        );
    }

    #[test]
    fn plain_file_urls_keep_their_last_segment() {
        assert_eq!(
            derive_output("https://example.com/a/b/model.gguf?token=x"),
            "model.gguf"
        );
        assert_eq!(
            derive_output("https://github.com/o/r/releases/download/v1/app.tar.gz"),
            "app.tar.gz"
        );
    }

    #[test]
    fn magnet_links_ask_for_an_explicit_path() {
        assert_eq!(derive_output("magnet:?xt=urn:btih:abc"), "");
    }

    #[test]
    fn a_bare_repo_url_falls_back_to_the_repo_name() {
        assert_eq!(derive_output("https://github.com/o/photocraft"), "photocraft");
    }

    #[test]
    fn routed_archive_is_named_as_a_directory() {
        assert_eq!(
            derive_submission_output("https://codeload.github.com/storytold/photocraft/zip/refs/heads/main"),
            "photocraft-main"
        );
        assert_eq!(
            derive_submission_output("https://github.com/o/r"),
            "r"
        );
    }

    #[test]
    fn release_assets_are_not_routed_to_repo_mode() {
        assert_eq!(
            derive_submission_output("https://github.com/o/r/releases/download/v1/app.tar.gz"),
            "app.tar.gz"
        );
    }
}
