//! Bilibili authentication, signing, TV QR login, and credential helpers.

use std::collections::BTreeMap;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use reqwest::blocking::Client;
use reqwest::header::COOKIE;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{BilibiliError, Result};

pub const DEFAULT_PASSPORT_BASE_URL: &str = "https://passport.bilibili.com";
pub const DEFAULT_API_BASE_URL: &str = "https://api.bilibili.com";

const TV_QR_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Bilibili client app-key pairs used for signed API requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppKeyStore {
    BiliTV,
    Android,
    BCutAndroid,
}

impl AppKeyStore {
    pub fn app_key(self) -> &'static str {
        match self {
            Self::BiliTV => "4409e2ce8ffd12b8",
            Self::Android => "783bbb7264451d82",
            Self::BCutAndroid => "5dce947fe22167f9",
        }
    }

    pub fn appsec(self) -> &'static str {
        match self {
            Self::BiliTV => "59b43e04ad6965f34319062b478f83dd",
            Self::Android => "2653583c8873dea268ab9386918b1d65",
            Self::BCutAndroid => "5491a31c6bc11fb764a9b1f8d4acf092",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::BiliTV => "BiliTV",
            Self::Android => "Android",
            Self::BCutAndroid => "BCutAndroid",
        }
    }

    pub fn from_platform_name(name: Option<&str>) -> Result<Self> {
        match name {
            Some("BiliTV") => Ok(Self::BiliTV),
            Some("Android") | None => Ok(Self::Android),
            Some("BCutAndroid") => Ok(Self::BCutAndroid),
            Some(other) => Err(BilibiliError::Auth(format!(
                "unsupported Bilibili token platform: {other}"
            ))),
        }
    }
}

/// Single HTTP cookie stored in Bilibili credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BiliCookie {
    pub name: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires: Option<u64>,
}

/// In-memory Bilibili account credentials used by [`super::BilibiliClient`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BilibiliCredentials {
    pub mid: String,
    pub uname: String,
    pub cookies: Vec<BiliCookie>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl BilibiliCredentials {
    /// Returns the `bili_jct` CSRF token required by Bilibili Web APIs.
    pub fn csrf(&self) -> Result<&str> {
        self.cookie_value("bili_jct")
            .filter(|v| !v.is_empty())
            .ok_or_else(|| BilibiliError::Auth("missing bili_jct cookie".to_string()))
    }

    /// Returns the value of a named cookie if present.
    pub fn cookie_value(&self, name: &str) -> Option<&str> {
        self.cookies
            .iter()
            .find(|c| c.name == name)
            .map(|c| c.value.as_str())
    }

    /// Returns a formatted HTTP `Cookie` header value.
    pub fn cookie_header(&self) -> String {
        self.cookies
            .iter()
            .map(|c| format!("{}={}", c.name, c.value))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// Returns true if `SESSDATA` and `bili_jct` cookies are present and non-empty.
    pub fn has_web_cookies(&self) -> bool {
        self.cookie_value("SESSDATA").is_some_and(|v| !v.is_empty())
            && self.cookie_value("bili_jct").is_some_and(|v| !v.is_empty())
    }

    /// Parses credentials from `biliup` `cookies.json` or a flat cookie JSON object.
    pub fn from_json_str(raw: &str) -> Result<Self> {
        let value: Value = serde_json::from_str(raw)
            .map_err(|e| BilibiliError::Auth(format!("invalid cookie JSON: {e}")))?;

        // Check if already in Spout's BilibiliCredentials format
        if value.get("mid").and_then(Value::as_str).is_some()
            && value.get("cookies").and_then(Value::as_array).is_some()
        {
            let creds: Self = serde_json::from_value(value).map_err(|e| {
                BilibiliError::Auth(format!("invalid Bilibili credentials JSON: {e}"))
            })?;
            if !creds.has_web_cookies() {
                return Err(BilibiliError::Auth(
                    "Bilibili credentials must contain SESSDATA and bili_jct".to_string(),
                ));
            }
            return Ok(creds);
        }

        // Parse biliup's LoginInfo format: { token_info, cookie_info: { cookies: [...] }, platform }
        if let Some(cookie_arr) = value
            .get("cookie_info")
            .and_then(|c| c.get("cookies"))
            .and_then(Value::as_array)
            .or_else(|| value.get("cookies").and_then(Value::as_array))
        {
            let mut cookies = Vec::with_capacity(cookie_arr.len());
            for item in cookie_arr {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BilibiliError::Auth("cookie entry missing name".to_string()))?;
                let val = item
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| BilibiliError::Auth("cookie entry missing value".to_string()))?;
                cookies.push(BiliCookie {
                    name: name.to_string(),
                    value: val.to_string(),
                    domain: item
                        .get("domain")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    expires: item.get("expires").and_then(Value::as_u64),
                });
            }

            let token_info = value.get("token_info");
            let access_token = token_info
                .and_then(|t| t.get("access_token"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let refresh_token = token_info
                .and_then(|t| t.get("refresh_token"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let mid_from_token = token_info.and_then(|t| t.get("mid")).and_then(|m| {
                m.as_u64()
                    .map(|n| n.to_string())
                    .or_else(|| m.as_str().map(str::to_string))
            });
            let mid_from_cookie = cookies
                .iter()
                .find(|c| c.name == "DedeUserID")
                .map(|c| c.value.clone());
            let mid = mid_from_token
                .or(mid_from_cookie)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    BilibiliError::Auth("cookie JSON missing mid / DedeUserID".to_string())
                })?;

            let expires_in = token_info
                .and_then(|t| t.get("expires_in"))
                .and_then(Value::as_u64);
            let expires_at = expires_in.map(|secs| now_unix().saturating_add(secs));
            let uname = value
                .get("uname")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&mid)
                .to_string();
            let platform = value
                .get("platform")
                .and_then(Value::as_str)
                .map(str::to_string);

            let creds = Self {
                mid,
                uname,
                cookies,
                access_token,
                refresh_token,
                platform,
                expires_at,
            };
            if !creds.has_web_cookies() {
                return Err(BilibiliError::Auth(
                    "cookie JSON must contain non-empty SESSDATA and bili_jct".to_string(),
                ));
            }
            return Ok(creds);
        }

        // Flat object format: { "SESSDATA": "...", "bili_jct": "...", "DedeUserID": "..." }
        if let Some(obj) = value.as_object() {
            let sessdata = obj
                .get("SESSDATA")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BilibiliError::Auth("cookie JSON missing SESSDATA".to_string()))?;
            let bili_jct = obj
                .get("bili_jct")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BilibiliError::Auth("cookie JSON missing bili_jct".to_string()))?;
            let dede_user_id = obj
                .get("DedeUserID")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| BilibiliError::Auth("cookie JSON missing DedeUserID".to_string()))?;
            let mut cookies = vec![
                BiliCookie {
                    name: "SESSDATA".to_string(),
                    value: sessdata.to_string(),
                    domain: Some(".bilibili.com".to_string()),
                    expires: None,
                },
                BiliCookie {
                    name: "bili_jct".to_string(),
                    value: bili_jct.to_string(),
                    domain: Some(".bilibili.com".to_string()),
                    expires: None,
                },
                BiliCookie {
                    name: "DedeUserID".to_string(),
                    value: dede_user_id.to_string(),
                    domain: Some(".bilibili.com".to_string()),
                    expires: None,
                },
            ];
            for (k, v) in obj {
                if !matches!(k.as_str(), "SESSDATA" | "bili_jct" | "DedeUserID")
                    && let Some(val) = v.as_str()
                {
                    cookies.push(BiliCookie {
                        name: k.clone(),
                        value: val.to_string(),
                        domain: Some(".bilibili.com".to_string()),
                        expires: None,
                    });
                }
            }
            return Ok(Self {
                mid: dede_user_id.to_string(),
                uname: dede_user_id.to_string(),
                cookies,
                access_token: None,
                refresh_token: None,
                platform: None,
                expires_at: None,
            });
        }

        Err(BilibiliError::Auth(
            "unrecognized Bilibili cookie JSON format".to_string(),
        ))
    }
}

/// Active Bilibili TV QR login session returned by [`request_tv_qrcode`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCodeSession {
    pub url: String,
    pub auth_code: String,
}

#[derive(Debug, Deserialize)]
struct ApiEnvelope<T> {
    code: i64,
    #[serde(default)]
    message: String,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct QrCodeData {
    url: String,
    auth_code: String,
}

#[derive(Debug, Deserialize)]
struct LoginTokenInfo {
    mid: u64,
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    expires_in: u64,
}

#[derive(Debug, Deserialize)]
struct LoginCookieInfo {
    cookies: Vec<BiliCookie>,
}

#[derive(Debug, Deserialize)]
struct LoginResponseData {
    token_info: LoginTokenInfo,
    cookie_info: LoginCookieInfo,
}

#[derive(Debug, Deserialize)]
struct OAuthInfoData {
    #[serde(default)]
    refresh: bool,
}

/// Requests a TV login QR code URL and `auth_code`.
pub fn request_tv_qrcode(client: &Client, passport_base: &str) -> Result<QrCodeSession> {
    let mut params = BTreeMap::new();
    params.insert("appkey", AppKeyStore::BiliTV.app_key().to_string());
    params.insert("local_id", "0".to_string());
    params.insert("ts", now_unix().to_string());
    let signed = signed_pairs(&params, AppKeyStore::BiliTV.appsec());

    let url = format!(
        "{}/x/passport-tv-login/qrcode/auth_code",
        passport_base.trim_end_matches('/')
    );
    let resp: ApiEnvelope<QrCodeData> = client.post(url).form(&signed).send()?.json()?;
    if resp.code != 0 {
        return Err(BilibiliError::Api {
            code: resp.code,
            message: resp.message,
        });
    }
    let data = resp.data.ok_or_else(|| {
        BilibiliError::Auth("TV QR code response missing data payload".to_string())
    })?;
    Ok(QrCodeSession {
        url: data.url,
        auth_code: data.auth_code,
    })
}

/// Polls TV QR code login until confirmed or `timeout` elapses.
pub fn poll_tv_qrcode(
    client: &Client,
    passport_base: &str,
    auth_code: &str,
    timeout: Duration,
) -> Result<BilibiliCredentials> {
    let url = format!(
        "{}/x/passport-tv-login/qrcode/poll",
        passport_base.trim_end_matches('/')
    );
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(BilibiliError::Auth(
                "Bilibili QR login timed out before confirmation".to_string(),
            ));
        }

        let mut params = BTreeMap::new();
        params.insert("appkey", AppKeyStore::BiliTV.app_key().to_string());
        params.insert("auth_code", auth_code.to_string());
        params.insert("local_id", "0".to_string());
        params.insert("ts", now_unix().to_string());
        let signed = signed_pairs(&params, AppKeyStore::BiliTV.appsec());

        let resp: ApiEnvelope<LoginResponseData> = client
            .post(&url)
            .form(&signed)
            .send()?
            .error_for_status()?
            .json()?;

        match resp.code {
            0 => {
                let data = resp.data.ok_or_else(|| {
                    BilibiliError::Auth("TV QR poll succeeded without login data".to_string())
                })?;
                let mid = data.token_info.mid.to_string();
                return Ok(BilibiliCredentials {
                    uname: mid.clone(),
                    mid,
                    cookies: data.cookie_info.cookies,
                    access_token: Some(data.token_info.access_token),
                    refresh_token: Some(data.token_info.refresh_token),
                    platform: Some(AppKeyStore::BiliTV.as_str().to_string()),
                    expires_at: Some(now_unix().saturating_add(data.token_info.expires_in)),
                });
            }
            // 86039: not yet scanned/confirmed; 86090: scanned, awaiting confirmation
            86039 | 86090 => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    continue;
                }
                std::thread::sleep(TV_QR_POLL_INTERVAL.min(remaining));
            }
            86038 => {
                return Err(BilibiliError::Auth(
                    "Bilibili QR code expired; please retry login".to_string(),
                ));
            }
            other => {
                return Err(BilibiliError::Api {
                    code: other,
                    message: resp.message,
                });
            }
        }
    }
}

/// Checks whether the credential's `access_token` needs refresh (`true` => refresh needed).
pub fn validate_tokens(
    client: &Client,
    passport_base: &str,
    creds: &BilibiliCredentials,
) -> Result<bool> {
    let Some(access_token) = creds.access_token.as_deref().filter(|s| !s.is_empty()) else {
        return Ok(false);
    };
    let keypair = AppKeyStore::from_platform_name(creds.platform.as_deref())?;
    let mut params = BTreeMap::new();
    params.insert("access_key", access_token.to_string());
    params.insert("actionKey", "appkey".to_string());
    params.insert("appkey", keypair.app_key().to_string());
    params.insert("ts", now_unix().to_string());
    let signed = signed_pairs(&params, keypair.appsec());

    let url = format!(
        "{}/x/passport-login/oauth2/info",
        passport_base.trim_end_matches('/')
    );
    let resp: ApiEnvelope<OAuthInfoData> = client.get(url).query(&signed).send()?.json()?;
    if resp.code != 0 {
        return Err(BilibiliError::Api {
            code: resp.code,
            message: resp.message,
        });
    }
    Ok(resp.data.map(|d| d.refresh).unwrap_or(false))
}

/// Refreshes `access_token`, `refresh_token`, and cookies using `refresh_token`.
pub fn renew_tokens(
    client: &Client,
    passport_base: &str,
    creds: &BilibiliCredentials,
) -> Result<BilibiliCredentials> {
    let access_token = creds
        .access_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BilibiliError::Auth("cannot renew without access_token".to_string()))?;
    let refresh_token = creds
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BilibiliError::Auth("cannot renew without refresh_token".to_string()))?;
    let keypair = AppKeyStore::from_platform_name(creds.platform.as_deref())?;

    let mut params = BTreeMap::new();
    params.insert("access_key", access_token.to_string());
    params.insert("actionKey", "appkey".to_string());
    params.insert("appkey", keypair.app_key().to_string());
    params.insert("refresh_token", refresh_token.to_string());
    params.insert("ts", now_unix().to_string());
    let signed = signed_pairs(&params, keypair.appsec());

    let url = format!(
        "{}/x/passport-login/oauth2/refresh_token",
        passport_base.trim_end_matches('/')
    );
    let resp: ApiEnvelope<LoginResponseData> = client.post(url).form(&signed).send()?.json()?;
    if resp.code != 0 {
        return Err(BilibiliError::Api {
            code: resp.code,
            message: resp.message,
        });
    }
    let data = resp
        .data
        .ok_or_else(|| BilibiliError::Auth("token refresh missing data payload".to_string()))?;
    Ok(BilibiliCredentials {
        mid: data.token_info.mid.to_string(),
        uname: creds.uname.clone(),
        cookies: data.cookie_info.cookies,
        access_token: Some(data.token_info.access_token),
        refresh_token: Some(data.token_info.refresh_token),
        platform: creds.platform.clone(),
        expires_at: Some(now_unix().saturating_add(data.token_info.expires_in)),
    })
}

/// Fetches the authenticated user's `(mid, uname)` from `/x/space/myinfo`.
pub fn fetch_my_info(
    client: &Client,
    api_base: &str,
    creds: &BilibiliCredentials,
) -> Result<(String, String)> {
    let url = format!("{}/x/space/myinfo", api_base.trim_end_matches('/'));
    let resp: Value = client
        .get(url)
        .header(COOKIE, creds.cookie_header())
        .send()?
        .json()?;
    let code = resp.get("code").and_then(Value::as_i64).unwrap_or(-1);
    if code != 0 {
        let message = resp
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error")
            .to_string();
        return Err(BilibiliError::Api { code, message });
    }
    let data = resp
        .get("data")
        .ok_or_else(|| BilibiliError::Auth("myinfo response missing data".to_string()))?;
    let mid = data
        .get("mid")
        .and_then(|v| {
            v.as_u64()
                .map(|n| n.to_string())
                .or_else(|| v.as_str().map(str::to_string))
        })
        .unwrap_or_else(|| creds.mid.clone());
    let uname = data
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| BilibiliError::Auth("myinfo response missing account name".to_string()))?
        .to_string();
    Ok((mid, uname))
}

/// Signs sorted key-value pairs using Bilibili's `md5(urlencoded(params) + appsec)` algorithm.
pub fn signed_pairs(params: &BTreeMap<&str, String>, appsec: &str) -> Vec<(String, String)> {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in params {
        serializer.append_pair(k, v);
    }
    let encoded = serializer.finish();
    let mut to_hash = String::with_capacity(encoded.len() + appsec.len());
    to_hash.push_str(&encoded);
    to_hash.push_str(appsec);
    let sign = md5_hex(to_hash.as_bytes());

    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| ((*k).to_string(), v.clone()))
        .collect();
    pairs.push(("sign".to_string(), sign));
    pairs
}

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Pure-Rust RFC 1321 MD5 digest formatted as 32 lowercase hex chars.
pub fn md5_hex(input: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
        0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
        0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
        0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
        0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
        0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
        0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
        0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
        0xeb86d391,
    ];

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut padded = input.to_vec();
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.as_chunks::<64>().0 {
        let m = chunk.as_chunks::<4>().0;

        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a
                .wrapping_add(f)
                .wrapping_add(K[i])
                .wrapping_add(u32::from_le_bytes(m[g]));
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }

        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = String::with_capacity(32);
    for word in [a0, b0, c0, d0] {
        for byte in word.to_le_bytes() {
            use std::fmt::Write as _;
            let _ = write!(out, "{byte:02x}");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex(b"a"), "0cc175b9c0f1b6a831c399e269772661");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex(b"message digest"),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );
        assert_eq!(
            md5_hex(b"abcdefghijklmnopqrstuvwxyz"),
            "c3fcd3d76192e4007dfb496cca67e13b"
        );
    }

    #[test]
    fn parses_biliup_and_flat_cookie_formats() {
        let biliup_json = r#"{
            "token_info": {
                "mid": 123456,
                "access_token": "acc",
                "refresh_token": "ref",
                "expires_in": 3600
            },
            "cookie_info": {
                "cookies": [
                    {"name": "SESSDATA", "value": "sess"},
                    {"name": "bili_jct", "value": "csrf"},
                    {"name": "DedeUserID", "value": "123456"}
                ]
            },
            "platform": "BiliTV"
        }"#;
        let creds = BilibiliCredentials::from_json_str(biliup_json).unwrap();
        assert_eq!(creds.mid, "123456");
        assert_eq!(creds.csrf().unwrap(), "csrf");
        assert_eq!(creds.access_token.as_deref(), Some("acc"));
        assert_eq!(creds.platform.as_deref(), Some("BiliTV"));

        let flat_json = r#"{"SESSDATA":"s","bili_jct":"j","DedeUserID":"999"}"#;
        let flat = BilibiliCredentials::from_json_str(flat_json).unwrap();
        assert_eq!(flat.mid, "999");
        assert_eq!(flat.csrf().unwrap(), "j");
        assert!(flat.access_token.is_none());
    }
}
