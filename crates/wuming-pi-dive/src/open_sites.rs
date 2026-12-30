//! Well-known sites an instant `open <name>` may mean when no local app or folder
//! has that name ("open YouTube", "打开 B站", "open the GitHub website").
//!
//! 1:1 port of Freefall's `src/freefall/open_sites.py` extended with common Chinese web services.
//! Only fixed curated HTTPS roots are returned — hosts are never synthesized from untrusted input.

/// Curated site name -> HTTPS root table.
const SITES: &[(&str, &str)] = &[
    // Freefall core sites
    ("youtube", "https://youtube.com"),
    ("github", "https://github.com"),
    ("gmail", "https://mail.google.com"),
    ("google drive", "https://drive.google.com"),
    ("google docs", "https://docs.google.com"),
    ("google maps", "https://maps.google.com"),
    ("wikipedia", "https://wikipedia.org"),
    ("reddit", "https://reddit.com"),
    ("linkedin", "https://linkedin.com"),
    // Popular Chinese / bilingual sites
    ("油管", "https://youtube.com"),
    ("谷歌", "https://www.google.com"),
    ("google", "https://www.google.com"),
    ("百度", "https://www.baidu.com"),
    ("baidu", "https://www.baidu.com"),
    ("b站", "https://www.bilibili.com"),
    ("哔哩哔哩", "https://www.bilibili.com"),
    ("bilibili", "https://www.bilibili.com"),
    ("知乎", "https://www.zhihu.com"),
    ("zhihu", "https://www.zhihu.com"),
    ("淘宝", "https://www.taobao.com"),
    ("taobao", "https://www.taobao.com"),
    ("京东", "https://www.jd.com"),
    ("jd", "https://www.jd.com"),
    ("抖音", "https://www.douyin.com"),
    ("douyin", "https://www.douyin.com"),
    ("微博", "https://weibo.com"),
    ("weibo", "https://weibo.com"),
    ("小红书", "https://www.xiaohongshu.com"),
    ("xiaohongshu", "https://www.xiaohongshu.com"),
    ("qq邮箱", "https://mail.qq.com"),
    ("qq mail", "https://mail.qq.com"),
    ("网易邮箱", "https://mail.163.com"),
    ("163邮箱", "https://mail.163.com"),
    ("维基百科", "https://zh.wikipedia.org"),
    ("deepseek", "https://chat.deepseek.com"),
    ("chatgpt", "https://chatgpt.com"),
    ("claude", "https://claude.ai"),
    ("gemini", "https://gemini.google.com"),
    ("领英", "https://linkedin.com"),
    ("豆瓣", "https://www.douban.com"),
    ("网易云音乐网页版", "https://music.163.com"),
];

/// Return the curated HTTPS root URL for a well-known site name (e.g. `"YouTube"`,
/// `"the GitHub website"`, `"B站网页"`), or `None` if not in the fixed table.
pub fn site_for(name: &str) -> Option<&'static str> {
    let trimmed = name
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '“' | '”' | '‘' | '’' | '。' | '！' | '.' | '!'));
    if trimmed.is_empty() {
        return None;
    }
    let mut key = trimmed
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if let Some(rest) = key.strip_prefix("the ") {
        key = rest.to_string();
    }
    for tail in [" website", " web site", " site", "网站", "官网", "网页"] {
        if let Some(rest) = key.strip_suffix(tail) {
            key = rest.trim().to_string();
            break;
        }
    }
    SITES
        .iter()
        .find_map(|&(k, url)| (k == key).then_some(url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_curated_english_and_chinese_sites_only() {
        assert_eq!(site_for("YouTube"), Some("https://youtube.com"));
        assert_eq!(site_for("the GitHub website"), Some("https://github.com"));
        assert_eq!(site_for("Google Docs"), Some("https://docs.google.com"));
        assert_eq!(site_for("B站官网"), Some("https://www.bilibili.com"));
        assert_eq!(site_for("知乎"), Some("https://www.zhihu.com"));
        assert_eq!(site_for("some random internal app"), None);
    }
}
