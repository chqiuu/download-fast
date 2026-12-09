pub fn validate_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "链接格式不正确".to_string())?;
    match parsed.scheme() {
        "http" | "https" => Ok(()),
        _ => Err("只支持 HTTP 和 HTTPS 链接".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_http_and_https_only() {
        assert_eq!(validate_url("https://example.com/a.bin"), Ok(()));
        assert_eq!(validate_url("http://127.0.0.1/a"), Ok(()));
        assert_eq!(
            validate_url("ftp://example.com/a"),
            Err("只支持 HTTP 和 HTTPS 链接".to_string())
        );
        assert_eq!(validate_url("not a url"), Err("链接格式不正确".to_string()));
    }
}
