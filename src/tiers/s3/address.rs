//! The address of S3 in one line, with its access:
//!
//! ```text
//! s3://[KEY:SECRET@]SERVICE[:PORT]/[BUCKET[/FOLDER]][?ssl=false&region=eu&session_token=...]
//! s3://[KEY:SECRET@]/[BUCKET[/FOLDER]][?region=eu-west-3]
//! ```
//!
//! What comes before the first `/` is always the service, never a bucket; without it, the service is AWS. Each part is
//! percent-encoded. Nothing else tells the access, no variable of the environment either: without a key, the requests are
//! not signed.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;

#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub struct Address {
    /// `https://host:port`, `None` for AWS.
    pub endpoint: Option<String>,
    pub region: Option<String>,
    pub keys: Option<Keys>,
    /// Empty when the address names none.
    pub bucket: String,
    /// Without the slashes around it, empty when the address names none.
    pub folder: String,
}

#[derive(Clone, PartialEq)]
pub struct Keys {
    pub id: String,
    pub secret: String,
    pub token: Option<String>,
}

impl fmt::Debug for Keys {
    fn fmt(&self, text: &mut fmt::Formatter) -> fmt::Result {
        text.write_str("***")
    }
}

impl Address {
    pub fn region(&self) -> &str {
        self.region.as_deref().unwrap_or("us-east-1")
    }

    /// Where the requests go; the name of the bucket follows.
    pub fn service(&self) -> String {
        self.endpoint.clone().unwrap_or_else(|| format!("https://s3.{}.amazonaws.com", self.region()))
    }
}

/// The errors do not quote the address: it holds a secret.
impl TryFrom<String> for Address {
    type Error = String;

    fn try_from(text: String) -> Result<Address, String> {
        let text = text.trim_matches(|letter| letter <= ' ');
        let rest = text.split_once("://").filter(|(scheme, _)| scheme.eq_ignore_ascii_case("s3"));
        let (_, rest) = rest.ok_or("an address of S3 starts with s3://")?;
        let (rest, query) = rest.split_once('?').unwrap_or((rest, ""));
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        // a secret can hold an @
        let (access, host) = authority.rsplit_once('@').map_or((None, authority), |(access, host)| (Some(access), host));

        let mut parameters = parameters(query)?;
        let scheme = match parameters.get("ssl").map(String::as_str) {
            None | Some("true") => "https",
            Some("false") => "http",
            Some(_) => return Err("ssl is either true or false".into()),
        };
        let path = match parameters.get("path_b64url") {
            Some(path) => URL_SAFE_NO_PAD.decode(path).ok().and_then(|path| String::from_utf8(path).ok()),
            None => percent_decode_str(path).decode_utf8().ok().map(Into::into),
        };
        let path = plain("path", path)?;
        let (bucket, folder) = path.split_once('/').unwrap_or((&path, ""));
        Ok(Address {
            endpoint: endpoint(scheme, host)?,
            region: parameters.remove("region").filter(|region| !region.is_empty()),
            keys: access.map(|access| keys(access, parameters.remove("session_token"))).transpose()?,
            bucket: bucket.into(),
            folder: folder.trim_matches('/').into(),
        })
    }
}

/// A part once decoded. One with a control character would forge a line of a request or of a log.
fn plain(what: &str, part: Option<String>) -> Result<String, String> {
    let part = part.ok_or_else(|| format!("the {what} cannot be decoded"))?;
    if part.contains(|letter: char| letter.is_ascii_control()) { Err(format!("a control character in the {what}")) } else { Ok(part) }
}

fn decoded(what: &str, part: &str) -> Result<String, String> {
    plain(what, percent_decode_str(part).decode_utf8().ok().map(Into::into))
}

fn parameters(query: &str) -> Result<HashMap<String, String>, String> {
    let mut parameters = HashMap::new();
    for parameter in query.split('&').filter(|parameter| !parameter.is_empty()) {
        let (name, value) = parameter.split_once('=').unwrap_or((parameter, ""));
        let (name, value) = (decoded("parameters", name)?, decoded("parameters", value)?);
        if parameters.insert(name, value).is_some() {
            return Err("a parameter is given twice".into());
        }
    }
    Ok(parameters)
}

fn keys(access: &str, token: Option<String>) -> Result<Keys, String> {
    let (id, secret) = access.split_once(':').unwrap_or((access, ""));
    let (id, secret) = (decoded("key", id)?, decoded("secret", secret)?);
    if id.is_empty() || secret.is_empty() {
        return Err("a key and its secret go together: s3://KEY:SECRET@...".into());
    }
    Ok(Keys { id, secret, token })
}

fn endpoint(scheme: &str, host: &str) -> Result<Option<String>, String> {
    // the colons of an IPv6 address, which is between brackets, do not announce a port
    let end = host.rfind(']').map_or(0, |bracket| bracket + 1);
    let (name, port) = match host[end..].find(':') {
        Some(colon) => (&host[..end + colon], &host[end + colon..]),
        None => (host, ""),
    };
    if !port.is_empty() && !port[1..].parse::<u16>().is_ok_and(|_| port[1..].bytes().all(|digit| digit.is_ascii_digit())) {
        return Err("the port is not a number under 65536".into());
    }
    let ipv6 = name.strip_prefix('[').and_then(|name| name.strip_suffix(']'));
    let bare = decoded("host", ipv6.unwrap_or(name))?;
    // decoded, a host could otherwise become another one
    if bare.contains(|letter: char| letter.is_whitespace() || "@/\\?#[]".contains(letter) || (letter == ':' && ipv6.is_none())) {
        return Err("the host is not the name of a machine".into());
    }
    let lower = bare.to_ascii_lowercase();
    match (bare.is_empty(), ipv6) {
        (true, None) if port.is_empty() => Ok(None),
        (true, _) => Err("the host is missing".into()),
        _ if lower == "amazonaws.com" || lower.ends_with(".amazonaws.com") => Ok(None),
        (_, Some(_)) => Ok(Some(format!("{scheme}://[{bare}]{port}"))),
        (_, None) => Ok(Some(format!("{scheme}://{bare}{port}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<Address, String> {
        Address::try_from(text.to_string())
    }

    fn keys(id: &str, secret: &str) -> Option<Keys> {
        Some(Keys { id: id.into(), secret: secret.into(), token: None })
    }

    #[test]
    fn what_comes_first_is_the_service_then_the_bucket_then_the_folder() {
        for (text, endpoint, bucket, folder) in [
            ("s3:///models/kept/here", None, "models", "kept/here"),
            ("s3:///models/kept/", None, "models", "kept"),
            ("s3:///models", None, "models", ""),
            ("s3:///my.dotted.bucket/", None, "my.dotted.bucket", ""),
            ("s3://", None, "", ""),
            ("s3://models/kept/here", Some("https://models"), "kept", "here"),
            ("s3://s3.example.com/models", Some("https://s3.example.com"), "models", ""),
            ("s3://s3.example.com", Some("https://s3.example.com"), "", ""),
            ("s3://s3.example.com:9000?ssl=true", Some("https://s3.example.com:9000"), "", ""),
            ("s3://localhost:9000/models?ssl=false", Some("http://localhost:9000"), "models", ""),
            ("s3://192.0.2.10:9000/models", Some("https://192.0.2.10:9000"), "models", ""),
            ("s3://[2001:db8::1]/models", Some("https://[2001:db8::1]"), "models", ""),
            ("s3://[::1]:9000/models?ssl=false", Some("http://[::1]:9000"), "models", ""),
            ("s3://s3.eu-west-3.amazonaws.com/models", None, "models", ""),
            ("s3:///models/a%20folder%5C", None, "models", "a folder\\"),
            ("s3:///models/a folder\\", None, "models", "a folder\\"),
            ("s3://s3.example.com/ignored?path_b64url=bW9kZWxzL3ExICgyKSMzPw", Some("https://s3.example.com"), "models", "q1 (2)#3?"),
            (" \ts3:///models/kept\r\n", None, "models", "kept"),
            ("s3:///models/kept\u{a0}", None, "models", "kept\u{a0}"),
            ("S3:///models", None, "models", ""),
        ] {
            let address = parse(text).unwrap();
            assert_eq!((address.endpoint.as_deref(), &*address.bucket, &*address.folder), (endpoint, bucket, folder), "{text}");
            assert_eq!((address.keys, address.region), (None, None), "{text}");
        }
    }

    #[test]
    fn the_access_and_the_region_are_in_it() {
        assert_eq!(parse("s3://KEY:SECRET@/models").unwrap().keys, keys("KEY", "SECRET"));
        assert_eq!(parse("s3://KEY:se%2Fcr%2Bet@host/models").unwrap().keys, keys("KEY", "se/cr+et"));
        let odd = parse("s3://KEY:s@c:ret@host:1/models").unwrap();
        assert_eq!((odd.keys, odd.endpoint.as_deref()), (keys("KEY", "s@c:ret"), Some("https://host:1")));
        let whole = parse("s3://KEY:SECRET@host?session_token=a%2Bb&region=eu&other=ignored").unwrap();
        assert_eq!(whole.keys, Some(Keys { id: "KEY".into(), secret: "SECRET".into(), token: Some("a+b".into()) }));
        assert_eq!((whole.region(), &*whole.service()), ("eu", "https://host"));
        let aws = parse("s3:///models?region=eu-west-3").unwrap();
        assert_eq!(aws.service(), "https://s3.eu-west-3.amazonaws.com");
        assert_eq!(parse("s3:///models").unwrap().region(), "us-east-1");
    }

    #[test]
    fn what_cannot_be_an_address_is_refused_without_its_secret() {
        for text in [
            "",
            "https://host/s3cr3t",
            "s3:/models/s3cr3t",
            "s3://s3cr3t@/models",
            "s3://KEY:@host/s3cr3t",
            "s3://:s3cr3t@host/models",
            "s3://KEY:s3cr3t@host?ssl=FALSE",
            "s3://KEY:s3cr3t@host?ssl=",
            "s3://KEY:s3cr3t@/models?ssl=no",
            "s3://KEY:s3cr3t@host?region=a&region=b",
            "s3://KEY:s3cr3t@host:99999/models",
            "s3://KEY:s3cr3t@host:port/models",
            "s3://KEY:s3cr3t@host:+80/models",
            "s3://KEY:s3cr3t@:9000/models",
            "s3://KEY:s3cr3t@[]/models",
            "s3://KEY:s3cr3t@[::1/models",
            "s3://KEY:s3cr3t@one%2Ftwo/models",
            "s3://KEY:s3cr3t@one%40two/models",
            "s3://KEY:s3cr3t@host/a%0D%0Ab",
            "s3://KEY:s3cr3t@host/%FF",
            "s3://KEY:s3cr3t%00@host/models",
            "s3://KEY:s3cr3t@host?path_b64url=not*base64",
        ] {
            let error = parse(text).expect_err(text);
            assert!(!error.contains("s3cr3t"), "{error}");
        }
        let shown = format!("{:?}", parse("s3://KEY:s3cr3t@host/models?session_token=TOKEN").unwrap());
        assert!(shown.contains("models") && ["KEY", "s3cr3t", "TOKEN"].iter().all(|hidden| !shown.contains(hidden)), "{shown}");
    }
}
