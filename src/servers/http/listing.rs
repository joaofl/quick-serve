//! The HTML page listing a folder

use std::path::Path;

use crate::servers::stats;

use super::is_partial_upload;

/// Encodes a path segment for use in a URL
fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// Upload button for directory listings: each file is sent with a PUT
const UPLOAD_HTML: &str = r#"<div class="upload">
  <label>Upload files<input id="upload" type="file" multiple hidden></label>
  <span id="status">or drop files on this page</span>
</div>
<script>
const statusLine = document.getElementById('status');
async function send(files) {
  files = [...files];
  for (const [i, f] of files.entries()) {
    statusLine.textContent = `Uploading ${f.name} (${i + 1}/${files.length})…`;
    const r = await fetch(encodeURIComponent(f.name), { method: 'PUT', body: f });
    if (!r.ok) { statusLine.textContent = `${f.name}: ${r.status} ${await r.text()}`; return; }
  }
  location.reload();
}
document.getElementById('upload').addEventListener('change', e => send(e.target.files));
addEventListener('dragover', e => { e.preventDefault(); document.body.classList.add('drag'); });
addEventListener('dragleave', () => document.body.classList.remove('drag'));
addEventListener('drop', e => { e.preventDefault(); document.body.classList.remove('drag'); send(e.dataTransfer.files); });
</script>
"#;

/// Renders an HTML index of a directory
pub(super) async fn directory_listing(dir: &Path, url_path: &str, allow_upload: bool) -> std::io::Result<String> {
    let mut entries = Vec::new();
    let mut rd = tokio::fs::read_dir(dir).await?;
    while let Some(entry) = rd.next_entry().await? {
        let name = entry.file_name().to_string_lossy().to_string();
        let meta = entry.metadata().await.ok();
        let is_dir = meta.as_ref().map(|m| m.is_dir()).unwrap_or(false);
        let size = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified = meta.and_then(|m| m.modified().ok());
        entries.push((is_dir, name, size, modified));
    }
    entries.retain(|(_, name, _, _)| !is_partial_upload(name));
    // Directories first, then case-insensitive by name
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase())));

    let title = html_escape(url_path);
    let mut rows = String::new();
    if url_path != "/" {
        rows.push_str("<tr><td><a href=\"../\">../</a></td><td></td><td></td></tr>\n");
    }
    for (is_dir, name, size, modified) in &entries {
        let href = percent_encode(name) + if *is_dir { "/" } else { "" };
        let label = html_escape(name) + if *is_dir { "/" } else { "" };
        let size = if *is_dir { "—".to_string() } else { stats::human_bytes(*size) };
        let modified = modified
            .map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_default();
        let class = if *is_dir { "dir" } else { "file" };
        rows.push_str(&format!(
            "<tr class=\"{class}\"><td><a href=\"{href}\">{label}</a></td><td class=\"num\">{size}</td><td>{modified}</td></tr>\n"
        ));
    }

    Ok(format!(r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Index of {title}</title>
<style>
  :root {{ color-scheme: light dark; --fg:#1f2328; --muted:#656d76; --bg:#fff; --row:#f6f8fa; --link:#0969da; }}
  @media (prefers-color-scheme: dark) {{ :root {{ --fg:#e6edf3; --muted:#8d96a0; --bg:#0d1117; --row:#161b22; --link:#4493f8; }} }}
  body {{ font: 14px/1.5 system-ui, sans-serif; margin: 2rem auto; max-width: 960px; padding: 0 1rem; color: var(--fg); background: var(--bg); }}
  h1 {{ font-size: 1.25rem; font-weight: 600; word-break: break-all; }}
  table {{ width: 100%; border-collapse: collapse; }}
  th {{ text-align: left; color: var(--muted); font-weight: 500; border-bottom: 1px solid var(--row); padding: .4rem .6rem; }}
  td {{ padding: .35rem .6rem; font-family: ui-monospace, monospace; }}
  tr:nth-child(even) td {{ background: var(--row); }}
  td.num {{ text-align: right; white-space: nowrap; }}
  a {{ color: var(--link); text-decoration: none; }}
  a:hover {{ text-decoration: underline; }}
  tr.dir a {{ font-weight: 600; }}
  footer {{ margin-top: 1.5rem; color: var(--muted); font-size: 12px; }}
  .actions a {{ display: inline-block; padding: .3rem .8rem; border: 1px solid var(--link); border-radius: 6px; font-size: 13px; }}
  .upload {{ margin-top: 1.25rem; display: flex; gap: .75rem; align-items: center; color: var(--muted); }}
  .upload label {{ padding: .4rem .9rem; border-radius: 6px; background: var(--link); color: #fff; cursor: pointer; }}
  body.drag {{ outline: 3px dashed var(--link); outline-offset: -10px; }}
</style>
</head>
<body>
<h1>Index of {title}</h1>
{zip}<table>
<thead><tr><th>Name</th><th style="text-align:right">Size</th><th>Modified</th></tr></thead>
<tbody>
{rows}</tbody>
</table>
{upload}<footer>{count} entries · served by quick-serve {version}</footer>
</body>
</html>
"#, count = entries.len(), version = env!("CARGO_PKG_VERSION"), upload = if allow_upload { UPLOAD_HTML } else { "" },
    zip = if entries.is_empty() { "" } else { "<p class=\"actions\"><a href=\"?zip\" download>Download all as zip</a></p>\n" }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::servers::http::percent_decode;

    #[test]
    fn test_percent_encode_roundtrip() {
        for name in ["a b.txt", "café", "100%.bin", "x#y?z"] {
            assert_eq!(percent_decode(&percent_encode(name)).as_deref(), Some(name));
        }
        assert_eq!(percent_encode("image-1.2_final~.bin"), "image-1.2_final~.bin");
    }

    #[test]
    fn test_html_escape() {
        assert_eq!(html_escape("<a href=\"x\">&'"), "&lt;a href=&quot;x&quot;&gt;&amp;&#39;");
    }

    #[tokio::test]
    async fn test_directory_listing_escapes_and_sorts() {
        let dir = tempfile::tempdir().unwrap();
        // Characters every system allows in a name, but HTML does not in text
        std::fs::write(dir.path().join("b&c's.txt"), b"x").unwrap();
        std::fs::write(dir.path().join("A file.bin"), b"xy").unwrap();
        std::fs::create_dir(dir.path().join("zdir")).unwrap();

        let html = directory_listing(dir.path(), "/sub/", false).await.unwrap();
        assert!(html.contains("b&amp;c&#39;s.txt"));
        assert!(!html.contains("b&c's"));
        assert!(html.contains("href=\"A%20file.bin\""));
        assert!(html.contains("href=\"../\""));
        // Directories are listed before files
        assert!(html.find("zdir/").unwrap() < html.find("A file.bin").unwrap());
    }
}
