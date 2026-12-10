use std::collections::{BTreeMap, HashMap};

use extism_pdk::{Error, WithReturnCode};
use extism_pdk::{error, http, plugin_fn, var, FnResult, HttpRequest, Json};
use interfaces::{FolderListResponse, PCloudCredentialsSettings, PCloudFile, PCloudLinkResult, PCloudSettings, PCloudStatResult, PCloudUploadResult, TokenResponse};
use rs_plugin_common_interfaces::provider::{RsProviderAddRequest, RsProviderAddResponse, RsProviderEntry, RsProviderPath};
use rs_plugin_common_interfaces::request::RsRequestMethod;
use rs_plugin_common_interfaces::{CredentialType, CustomParam, CustomParamTypes, PluginCredential, PluginInformation, PluginType, RsRequest, RsPluginRequest};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use urlencoding::encode;
pub mod interfaces;

const DOWNLOAD_LINK_EXPIRY_MARGIN: Duration = Duration::seconds(60);
const DOWNLOAD_LINK_CACHE_CAPACITY: usize = 32;
const DOWNLOAD_LINK_CACHE_VARIABLE: &str = "pcloud-download-links-v1";

#[derive(Debug, Serialize, Deserialize)]
struct CachedDownloadLink {
    key: String,
    link: PCloudLinkResult,
    last_used: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DownloadLinkCache {
    entries: Vec<CachedDownloadLink>,
    sequence: u64,
}

impl DownloadLinkCache {
    fn sweep_expired(&mut self, now: OffsetDateTime) {
        self.entries.retain(|entry| download_link_is_reusable(&entry.link, now));
    }

    fn next_sequence(&mut self) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.sequence
    }

    fn get(&mut self, key: &str, now: OffsetDateTime) -> Option<PCloudLinkResult> {
        self.sweep_expired(now);
        let position = self.entries.iter().position(|entry| entry.key == key)?;
        let sequence = self.next_sequence();
        self.entries[position].last_used = sequence;
        Some(self.entries[position].link.clone())
    }

    fn insert(&mut self, key: String, link: PCloudLinkResult, now: OffsetDateTime) {
        self.sweep_expired(now);
        if !download_link_is_reusable(&link, now) {
            return;
        }
        let sequence = self.next_sequence();
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.key == key) {
            entry.link = link;
            entry.last_used = sequence;
            return;
        }
        if self.entries.len() >= DOWNLOAD_LINK_CACHE_CAPACITY {
            if let Some((position, _)) = self.entries.iter().enumerate().min_by_key(|(_, entry)| entry.last_used) {
                self.entries.swap_remove(position);
            }
        }
        self.entries.push(CachedDownloadLink { key, link, last_used: sequence });
    }

    fn remove(&mut self, key: &str) -> bool {
        let previous_len = self.entries.len();
        self.entries.retain(|entry| entry.key != key);
        self.entries.len() != previous_len
    }
}
#[plugin_fn]
pub fn infos() -> FnResult<Json<PluginInformation>> {
    Ok(Json(
        infos_internal()
    ))
}

pub static DEFAULT_CLIENT_ID: &str = "4zSGTdUSUBV";
pub static DEFAULT_CLIENT_SECRET: &str = "uoUSvu8YcxXzb2iRGssdhyuFr9sk";

pub fn infos_internal() -> PluginInformation {
    PluginInformation { 
        name: "pcloud".into(), 
        capabilities: vec![PluginType::Provider], 
        version: 5,
        repo: Some("https://github.com/neckaros/rs-plugin-provider-pcloud".into()),
        interface_version: 1, 
        publisher: "neckaros".into(), 
        description: "PCloud provider".into(), 
        settings: vec![
            CustomParam { name: "client_id".to_owned(), param: CustomParamTypes::Text(None), description: Some("You can provide your own clientid and client secret if you wish".to_owned()), required:false },
            CustomParam { name: "client_secret".to_owned(), param: CustomParamTypes::Text(None), description: Some("You can provide your own clientid and client secret if you wish".to_owned()), required:false }
        ],
        credential_kind: Some(CredentialType::Oauth { url: format!("https://my.pcloud.com/oauth2/authorize?response_type=code&client_id={}&state=#state#&redirect_uri=#redirecturi#", DEFAULT_CLIENT_ID) }), 
        ..Default::default() }

}

fn download_link_cache_key(hostname: &str, token: &str, root: &str, source: &str) -> String {
    let mut hasher = Sha256::new();
    let root_scope = if source.starts_with('/') { root } else { "" };
    for value in [hostname, token, root_scope, source] {
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    }
    format!("pcloud-download-link:{:x}", hasher.finalize())
}

fn download_link_is_reusable(link: &PCloudLinkResult, now: OffsetDateTime) -> bool {
    link.expires > now + DOWNLOAD_LINK_EXPIRY_MARGIN
}

fn load_download_link_cache() -> DownloadLinkCache {
    var::get::<String>(DOWNLOAD_LINK_CACHE_VARIABLE)
        .ok()
        .flatten()
        .and_then(|cached| serde_json::from_str(&cached).ok())
        .unwrap_or_default()
}

fn save_download_link_cache(cache: &DownloadLinkCache) {
    if let Ok(serialized) = serde_json::to_string(cache) {
        if let Err(cache_error) = var::set(DOWNLOAD_LINK_CACHE_VARIABLE, serialized) {
            error!("Unable to cache pCloud download links: {:?}", cache_error);
        }
    }
}

fn cached_download_link(cache_key: &str) -> Option<PCloudLinkResult> {
    let mut cache = load_download_link_cache();
    let link = cache.get(cache_key, OffsetDateTime::now_utc());
    save_download_link_cache(&cache);
    link
}

fn cache_download_link(cache_key: &str, link: &PCloudLinkResult) {
    let mut cache = load_download_link_cache();
    cache.insert(cache_key.to_string(), link.clone(), OffsetDateTime::now_utc());
    save_download_link_cache(&cache);
}

fn evict_cached_download_link(cache_key: &str) {
    let mut cache = load_download_link_cache();
    if cache.remove(cache_key) {
        save_download_link_cache(&cache);
    }
}

pub fn settings_from_value(value: Value)-> FnResult<PCloudSettings> {
    let user_settings: PCloudSettings = serde_json::from_value(value).map_err(|e| {
        error!("Error deserializing settings: {:?}", e);
        Error::msg("Unable to deserialize settings")
})?;

    Ok(user_settings)
}

pub fn parse_credentials_settings(value: Value)-> FnResult<PCloudCredentialsSettings> {
    let cred_settings: PCloudCredentialsSettings = serde_json::from_value(value).map_err(|e| {
        error!("Error deserializing credentials settings: {:?}", e);
        Error::msg(format!("Unable to deserialize credentials settings: {:?}", e))
})?;

    Ok(cred_settings)
}

pub fn get_oauth_url(settings: PCloudSettings) -> String {
    format!("https://my.pcloud.com/oauth2/authorize?response_type=code&client_id={}&state=#state#&redirect_uri=#redirecturi#", settings.client_id)
}

/// URL of a pCloud API method, with its parameters URL-encoded.
fn api_url(hostname: &str, method: &str, params: &[(&str, &str)]) -> String {
    let query = params.iter().map(|(key, value)| format!("{}={}", key, encode(value))).collect::<Vec<_>>().join("&");
    format!("https://{}/{}?{}", hostname, method, query)
}

pub fn get_url(path: String, credential: &PluginCredential, params: HashMap<&str, String>) -> FnResult<RsRequest> {
    let pcloud_credential: PCloudCredentialsSettings = parse_credentials_settings(credential.settings.clone())?;
    let mut params = params.into_iter().collect::<Vec<_>>();
    params.sort();
    let params = params.iter().map(|(key, value)| (*key, value.as_str())).collect::<Vec<_>>();
    Ok(RsRequest {
        url: api_url(&pcloud_credential.hostname, path.trim_start_matches('/'), &params),
        headers: Some(vec![("authorization".to_owned(), format!("Bearer {}", credential.password.clone().unwrap_or_default()))]),
        method: RsRequestMethod::Post,
        ..Default::default()
    })
}

/// Status returned to the server for a pCloud error code (https://docs.pcloud.com/errors/).
fn pcloud_error_status(code: u64) -> i32 {
    match code {
        // Log in required, log in failed, invalid access token.
        1000 | 2000 | 2094 => 401,
        // Access denied.
        2003 => 403,
        // Parent folder, folder or file not found.
        2002 | 2005 | 2009 => 404,
        // Too many login tries.
        4000 => 429,
        // Over quota.
        2008 => 507,
        // Internal error, internal upload error.
        5000 | 5001 => 503,
        _ => 500,
    }
}

/// Reads a pCloud answer. pCloud reports errors in the body, as a non-zero `result`; an
/// answer without a numeric `result` isn't pCloud's and never counts as a success.
fn parse_pcloud<T: DeserializeOwned>(body: &[u8], action: &str) -> FnResult<T> {
    let unexpected = || {
        error!("{}: unexpected pCloud answer: {}", action, String::from_utf8_lossy(body));
        WithReturnCode::new(Error::msg(format!("{}: unexpected pCloud answer", action)), 502)
    };
    let value: Value = serde_json::from_slice(body).map_err(|_| unexpected())?;
    let code = value.get("result").and_then(Value::as_u64).ok_or_else(unexpected)?;
    if code != 0 {
        let message = value.get("error").and_then(Value::as_str).unwrap_or("unknown pCloud error");
        return Err(WithReturnCode::new(Error::msg(format!("{}: {}", action, message)), pcloud_error_status(code)));
    }
    serde_json::from_value(value).map_err(|parse_error| {
        WithReturnCode::new(Error::msg(format!("{}: unable to read pCloud answer: {}", action, parse_error)), 502)
    })
}

/// Calls a pCloud API method and reads its answer.
fn pcloud_get<T: DeserializeOwned>(hostname: &str, token: Option<&str>, method: &str, params: &[(&str, &str)], action: &str) -> FnResult<T> {
    let headers = token
        .map(|token| BTreeMap::from([("authorization".to_owned(), format!("Bearer {}", token))]))
        .unwrap_or_default();
    let req = HttpRequest {
        url: api_url(hostname, method, params),
        headers,
        method: Some("GET".into()),
    };
    let res = http::request::<()>(&req, None).map_err(|request_error| {
        WithReturnCode::new(Error::msg(format!("{}: unable to reach pCloud: {}", action, request_error)), 502)
    })?;
    parse_pcloud(&res.body(), action)
}

/// pCloud parameter for a file: a path when the source starts with `/` (inside `root`), its id otherwise.
fn file_param(root: &str, source: &str) -> (&'static str, String) {
    if source.starts_with('/') {
        ("path", format!("{}{}", root.trim_end_matches('/'), source))
    } else {
        ("fileid", source.to_string())
    }
}

/// pCloud parameter for a folder: a path when the source starts with `/`, its id otherwise (`0` is the root).
fn folder_param(source: &str) -> (&'static str, String) {
    if source.starts_with('/') {
        ("path", source.to_string())
    } else if source.is_empty() {
        ("folderid", "0".to_string())
    } else {
        ("folderid", source.to_string())
    }
}

/// Hostname and access token of the request's credential.
fn connection(credential: Option<PluginCredential>) -> FnResult<(String, String)> {
    let credential = credential.ok_or(Error::msg("Token not provided"))?;
    let token = credential.password.ok_or(Error::msg("Token not provided"))?;
    let pcloud_credential = parse_credentials_settings(credential.settings)?;
    Ok((pcloud_credential.hostname, token))
}

#[plugin_fn]
pub fn upload_request(Json(settings): Json<RsPluginRequest<RsProviderAddRequest>>) -> FnResult<Json<RsProviderAddResponse>> {
    let credential = settings.credential.ok_or(Error::msg("No code provided"))?;
    let pcloud_credential = parse_credentials_settings(credential.settings.clone())?;

    // Ensure the target folder exists
    pcloud_get::<Value>(
        &pcloud_credential.hostname,
        credential.password.as_deref(),
        "createfolderifnotexists",
        &[("path", settings.request.root.as_str())],
        "Error creating folder")?;

    let request: RsRequest = get_url(
        "/uploadfile".to_string(),
        &credential,
        HashMap::from([("filename", settings.request.name),
        ("path", settings.request.root),
        ("nopartial", "1".to_string()),
        ("renameifexists", (if settings.request.overwrite { "0" } else { "1"}).to_string())]))?;
       Ok(Json(
            RsProviderAddResponse { request, multipart: None, source: None, packets: None }
        ))
}


#[plugin_fn]
pub fn upload_response(Json(settings): Json<RsPluginRequest<String>>) -> FnResult<Json<RsProviderEntry>> {
    let response: PCloudUploadResult = parse_pcloud(settings.request.as_bytes(), "Upload error")?;
    let file = response.metadata.into_iter().next().ok_or(WithReturnCode::new(Error::msg("Upload error: pCloud returned no file"), 502))?;
    Ok(Json(file.into()))
}

#[plugin_fn]
pub fn download_request(Json(request): Json<RsPluginRequest<RsProviderPath>>) -> FnResult<Json<RsRequest>> {
    let (hostname, token) = connection(request.credential)?;
    let source = request.request.source;
    let root = request.request.root.unwrap_or_else(|| "/".to_string());
    let cache_key = download_link_cache_key(&hostname, &token, &root, &source);

    if let Some(link) = cached_download_link(&cache_key) {
        return Ok(Json(link.into()));
    }

    let (key, value) = file_param(&root, &source);
    let link: PCloudLinkResult = pcloud_get(&hostname, Some(&token), "getfilelink", &[(key, value.as_str())], "Error getting file link")?;
    if link.hosts.is_empty() {
        return Err(WithReturnCode::new(Error::msg("Error getting file link: pCloud returned no host"), 502));
    }
    cache_download_link(&cache_key, &link);
    Ok(Json(link.into()))
}


#[plugin_fn]
pub fn remove_file(Json(request): Json<RsPluginRequest<RsProviderPath>>) -> FnResult<()> {
    let (hostname, token) = connection(request.credential)?;
    let source = request.request.source;
    let root = request.request.root.unwrap_or_else(|| "/".to_string());
    let cache_key = download_link_cache_key(&hostname, &token, &root, &source);

    let (key, value) = file_param(&root, &source);
    let result = pcloud_get::<Value>(&hostname, Some(&token), "deletefile", &[(key, value.as_str())], "Error deleting file");
    // A file already gone (404) has no link worth keeping either.
    if result.as_ref().map_or_else(|error| error.1 == 404, |_| true) {
        evict_cached_download_link(&cache_key);
    }
    result.map(|_| ())
}

#[plugin_fn]
pub fn exchange_token(Json(settings): Json<RsPluginRequest<HashMap<String, String>>>) -> FnResult<Json<PluginCredential>> {
    let code = settings.request.get("code").ok_or(Error::msg("No code provided"))?;
    let hostname = settings.request.get("hostname").ok_or(Error::msg("No hostname provided"))?;
    let locationid = settings.request.get("locationid").ok_or(Error::msg("No locationid provided"))?;
    let plugin_settings = settings_from_value(settings.plugin_settings)?;

    let cred_settings = PCloudCredentialsSettings {
        hostname: hostname.to_string(),
        locationid: locationid.to_string()
    };

    let result = exchange_token_internal(hostname, code, DEFAULT_CLIENT_ID, DEFAULT_CLIENT_SECRET)?;

    let cred = PluginCredential {
        kind: CredentialType::Oauth { url: get_oauth_url(plugin_settings) },
        login: None,
        password: Some(result.access_token),
        settings: json!(cred_settings),
        refresh_token: None,
        expires: None,
        ..Default::default()
    };
    Ok(Json(cred))
}

fn exchange_token_internal(hostname: &str, code: &str, client_id: &str, client_secret: &str) -> FnResult<TokenResponse> {
    pcloud_get(
        hostname,
        None,
        "oauth2_token",
        &[("client_id", client_id), ("client_secret", client_secret), ("code", code)],
        "Error getting token")
}

#[plugin_fn]
pub fn list_path(Json(request): Json<RsPluginRequest<RsProviderPath>>) -> FnResult<Json<Vec<RsProviderEntry>>> {
    let (hostname, token) = connection(request.credential)?;

    let paths = list_path_internal(&hostname, &token, &request.request.source)?;

    let entries = paths.into_iter().map(|p| p.into()).collect::<Vec<RsProviderEntry>>();
    Ok(Json(entries))
}
fn list_path_internal(hostname: &str, token: &str, path: &str) -> FnResult<Vec<PCloudFile>> {
    let (key, value) = folder_param(path);
    let response: FolderListResponse = pcloud_get(hostname, Some(token), "listfolder", &[(key, value.as_str())], "Error fetching folder content")?;
    Ok(response.metadata.contents)
}

#[plugin_fn]
pub fn file_info(Json(request): Json<RsPluginRequest<RsProviderPath>>) -> FnResult<Json<RsProviderEntry>> {
    let (hostname, token) = connection(request.credential)?;
    let root = request.request.root.unwrap_or_else(|| "/".to_string());

    let (key, value) = file_param(&root, &request.request.source);
    let stat: PCloudStatResult = pcloud_get(&hostname, Some(&token), "stat", &[(key, value.as_str())], "Error fetching file info")?;
    Ok(Json(stat.metadata.into()))
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_url() -> Result<(), Box<dyn std::error::Error>> {
        let credential = "{\"kind\": \"oauth\", \"password\": \"pwd\", \"settings\": {\"hostname\": \"eapi.pcloud.com\", \"locationid\": \"2\"}}";
        let credential: PluginCredential = serde_json::from_str(credential)?;

        let request = get_url("/testpath".to_owned(), &credential, HashMap::from([("test", "toto & co".to_owned()), ("a", "1".to_owned())])).unwrap();
        assert_eq!("https://eapi.pcloud.com/testpath?a=1&test=toto%20%26%20co", request.url);
        assert_eq!(Some(vec![("authorization".to_owned(), "Bearer pwd".to_owned())]), request.headers);
        Ok(())
    }

    #[test]
    fn files_are_addressed_by_path_inside_root_or_by_id() {
        assert_eq!(("path", "/Redseat/a b.cbz".to_string()), file_param("/Redseat/", "/a b.cbz"));
        assert_eq!(("path", "/a.cbz".to_string()), file_param("/", "/a.cbz"));
        assert_eq!(("fileid", "123".to_string()), file_param("/Redseat", "123"));
        assert_eq!(("folderid", "0".to_string()), folder_param(""));
        assert_eq!(("folderid", "42".to_string()), folder_param("42"));
        assert_eq!(("path", "/Redseat".to_string()), folder_param("/Redseat"));
        assert_eq!("https://eapi.pcloud.com/deletefile?path=%2Fa%20%23b.cbz", api_url("eapi.pcloud.com", "deletefile", &[("path", "/a #b.cbz")]));
    }

    #[test]
    fn pcloud_errors_keep_their_meaning() {
        let missing = parse_pcloud::<Value>(br#"{"result": 2009, "error": "File not found."}"#, "Error deleting file").unwrap_err();
        assert_eq!(404, missing.1);
        assert_eq!("Error deleting file: File not found.", missing.0.to_string());

        let token = parse_pcloud::<Value>(br#"{"result": 2094, "error": "Invalid 'access_token' provided."}"#, "Error").unwrap_err();
        assert_eq!(401, token.1);
        let other = parse_pcloud::<Value>(br#"{"result": 1234, "error": "Other"}"#, "Error").unwrap_err();
        assert_eq!(500, other.1);
        let not_json = parse_pcloud::<Value>(b"<html>", "Error").unwrap_err();
        assert_eq!(502, not_json.1);
        let no_result = parse_pcloud::<Value>(br#"{"error": "Service unavailable"}"#, "Error").unwrap_err();
        assert_eq!(502, no_result.1);

        let token: TokenResponse = parse_pcloud(br#"{"result": 0, "access_token": "abc"}"#, "Error").unwrap();
        assert_eq!("abc", token.access_token);
        let upload: PCloudUploadResult = parse_pcloud(br#"{"result": 0, "metadata": [{"name": "a", "isfolder": false, "fileid": 7}]}"#, "Error").unwrap();
        assert_eq!(Some(7), upload.metadata[0].fileid);
    }

    #[test]
    fn plugin_version_matches_package_minor_version() {
        let package_minor = env!("CARGO_PKG_VERSION_MINOR").parse::<u16>().unwrap();
        assert_eq!(infos_internal().version, package_minor);
    }

    #[test]
    fn download_link_cache_is_scoped_to_credentials_and_source() {
        let base = download_link_cache_key("eapi.pcloud.com", "token-a", "/mangas", "123");
        assert_eq!(base, download_link_cache_key("eapi.pcloud.com", "token-a", "/mangas", "123"));
        assert_ne!(base, download_link_cache_key("eapi.pcloud.com", "token-b", "/mangas", "123"));
        assert_ne!(base, download_link_cache_key("eapi.pcloud.com", "token-a", "/mangas", "456"));
        assert_eq!(base, download_link_cache_key("eapi.pcloud.com", "token-a", "/other", "123"));
        assert_ne!(
            download_link_cache_key("eapi.pcloud.com", "token-a", "/mangas", "/chapter.cbz"),
            download_link_cache_key("eapi.pcloud.com", "token-a", "/other", "/chapter.cbz")
        );
    }

    #[test]
    fn download_link_cache_respects_expiry_margin() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let mut link = PCloudLinkResult {
            result: 0,
            path: "/download".to_string(),
            expires: now + Duration::seconds(61),
            hosts: vec!["example.test".to_string()],
        };
        assert!(download_link_is_reusable(&link, now));

        link.expires = now + Duration::seconds(60);
        assert!(!download_link_is_reusable(&link, now));
    }

    #[test]
    fn download_link_cache_sweeps_expired_entries_and_evicts_lru() {
        let now = OffsetDateTime::from_unix_timestamp(1_700_000_000).unwrap();
        let link = |expires| PCloudLinkResult {
            result: 0,
            path: "/download".to_string(),
            expires,
            hosts: vec!["example.test".to_string()],
        };
        let mut cache = DownloadLinkCache::default();
        cache.insert("expired".to_string(), link(now + Duration::seconds(30)), now);
        for index in 0..DOWNLOAD_LINK_CACHE_CAPACITY {
            cache.insert(index.to_string(), link(now + Duration::hours(1)), now);
        }
        assert_eq!(cache.entries.len(), DOWNLOAD_LINK_CACHE_CAPACITY);
        assert!(cache.entries.iter().all(|entry| entry.key != "expired"));

        assert!(cache.get("0", now).is_some());
        cache.insert("new".to_string(), link(now + Duration::hours(1)), now);
        assert_eq!(cache.entries.len(), DOWNLOAD_LINK_CACHE_CAPACITY);
        assert!(cache.entries.iter().any(|entry| entry.key == "0"));
        assert!(cache.entries.iter().all(|entry| entry.key != "1"));

        assert!(cache.remove("0"));
        assert!(cache.entries.iter().all(|entry| entry.key != "0"));
        assert!(!cache.remove("missing"));
    }
}
