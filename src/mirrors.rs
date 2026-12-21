//! Mirror routing: the highest-leverage performance feature (10-25x on cross-border links).
//! Rewrites well-known hosts to fast mirrors while always keeping the original URL as final fallback.
use url::Url;

#[derive(Debug, Clone)]
pub struct MirrorRule {
    pub host_suffix: &'static str,
    pub rewrites: &'static [&'static str],
}

/// Static mirror table. Format strings use `{rest}` for the URL path+query after the host.
pub static MIRROR_RULES: &[MirrorRule] = &[
    MirrorRule {
        host_suffix: "huggingface.co",
        rewrites: &[
            "https://hf-mirror.com/{rest}",
            "https://hf-mirror.123.com/{rest}",
        ],
    },
    MirrorRule {
        // codeload: dynamic zip/tar generation, no Content-Length, no Range support.
        // Measured 2026-12-03: only the gh-proxy family proxies codeload at all.
        // ghfast.top answers 403 here; ghproxy.net / gh.llkk.cc / ghproxy.cc are dead.
        // NOTE: must appear BEFORE github.com rule (host ends with both suffixes).
        host_suffix: "codeload.github.com",
        rewrites: &[
            "https://gh-proxy.com/https://codeload.github.com/{rest}",
            "https://hk.gh-proxy.com/https://codeload.github.com/{rest}",
        ],
    },
    MirrorRule {
        // Ordered by measured throughput on release assets (hk > ghfast > gh-proxy).
        // github.moeyy.xyz was removed: it stopped resolving entirely.
        host_suffix: "github.com",
        rewrites: &[
            "https://hk.gh-proxy.com/https://github.com/{rest}",
            "https://ghfast.top/https://github.com/{rest}",
            "https://gh-proxy.com/https://github.com/{rest}",
        ],
    },
    MirrorRule {
        // The wheel bodies live on files.pythonhosted.org; pypi.org only 301s
        // there. Without this rule a PyPI download never touched a mirror.
        host_suffix: "files.pythonhosted.org",
        rewrites: &[
            "https://mirrors.aliyun.com/pypi/{rest}",
            "https://pypi.tuna.tsinghua.edu.cn/{rest}",
        ],
    },
    MirrorRule {
        host_suffix: "pypi.org",
        rewrites: &["https://pypi.tuna.tsinghua.edu.cn/{rest}"],
    },
    MirrorRule {
        // raw.githubusercontent.com hosts the GitHub file layer of repo mode and
        // many direct asset links. gh-proxy mirrors it with Range support.
        host_suffix: "raw.githubusercontent.com",
        rewrites: &[
            "https://gh-proxy.com/https://raw.githubusercontent.com/{rest}",
            "https://hk.gh-proxy.com/https://raw.githubusercontent.com/{rest}",
        ],
    },
    MirrorRule {
        host_suffix: "registry.npmjs.org",
        rewrites: &["https://registry.npmmirror.com/{rest}"],
    },
];

/// Return candidate URLs ordered: [mirrors..., original].
/// Original is ALWAYS last so a mirror failure never fails the task.
pub fn candidates(url: &str) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(parsed) = Url::parse(url) {
        if let Some(host) = parsed.host_str() {
            let rest = build_rest(&parsed);
            for rule in MIRROR_RULES {
                if host == rule.host_suffix || host.ends_with(&format!(".{}", rule.host_suffix)) {
                    for tmpl in rule.rewrites {
                        let rewritten = tmpl.replace("{rest}", &rest);
                        if rewritten != url && !out.contains(&rewritten) {
                            out.push(rewritten);
                        }
                    }
                    break;
                }
            }
        }
    }
    out.push(url.to_string());
    out
}

fn build_rest(url: &Url) -> String {
    let mut s = url.path().trim_start_matches('/').to_string();
    if let Some(q) = url.query() {
        s.push('?');
        s.push_str(q);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hf_returns_mirrors_then_original() {
        let url = "https://huggingface.co/org/model/resolve/main/model.safetensors";
        let c = candidates(url);
        assert_eq!(c.len(), 3);
        assert!(c[0].starts_with("https://hf-mirror.com/"));
        assert_eq!(c.last().unwrap(), url);
    }

    #[test]
    fn github_rewrite_preserves_path() {
        let url = "https://github.com/o/r/releases/download/v1/file.zip";
        let c = candidates(url);
        assert_eq!(c.len(), 4); // 3 mirrors + original
        assert!(c[0].contains("github.com/o/r/releases/download/v1/file.zip"));
        assert!(c[0].starts_with("https://hk.gh-proxy.com/"));
        assert_eq!(c.last().unwrap(), url);
    }

    #[test]
    fn codeload_uses_compatible_proxy() {
        let url = "https://codeload.github.com/o/r/zip/refs/heads/main";
        let c = candidates(url);
        assert_eq!(c.len(), 3); // 2 mirrors + original
        assert!(c[0].starts_with("https://gh-proxy.com/https://codeload.github.com/"));
        assert!(c[1].starts_with("https://hk.gh-proxy.com/https://codeload.github.com/"));
        assert_eq!(c.last().unwrap(), url);
    }

    #[test]
    fn unknown_host_only_original() {
        let url = "https://example.com/a.bin";
        let c = candidates(url);
        assert_eq!(c, vec![url.to_string()]);
    }

    #[test]
    fn pythonhosted_uses_pypi_mirrors_then_original() {
        let url = "https://files.pythonhosted.org/packages/ab/cd/pkg-1.0.whl";
        let c = candidates(url);
        assert_eq!(c.len(), 3);
        assert_eq!(
            c[0],
            "https://mirrors.aliyun.com/pypi/packages/ab/cd/pkg-1.0.whl"
        );
        assert_eq!(
            c[1],
            "https://pypi.tuna.tsinghua.edu.cn/packages/ab/cd/pkg-1.0.whl"
        );
        assert_eq!(c.last().unwrap(), url);
    }

    #[test]
    fn raw_github_uses_gh_proxy_then_original() {
        let url = "https://raw.githubusercontent.com/o/r/main/README.md";
        let c = candidates(url);
        assert_eq!(c.len(), 3);
        assert_eq!(
            c[0],
            "https://gh-proxy.com/https://raw.githubusercontent.com/o/r/main/README.md"
        );
        assert!(c[1].starts_with("https://hk.gh-proxy.com/"));
        assert_eq!(c.last().unwrap(), url);
    }
}
