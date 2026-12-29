use crate::{bearer_token::BearerToken, rest_api_builder::RestApiBuilder, RestApiError};
use reqwest::header::HeaderMap;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::sync::RwLock;

const DEFAULT_MAX_RETRIES: u32 = 3;
const DEFAULT_RETRY_BASE_DELAY: Duration = Duration::from_secs(1);
/// Upper bound on how long a single retry will wait, even if the server asks for more.
/// Prevents a hostile or misconfigured `Retry-After` from blocking the client indefinitely.
const DEFAULT_MAX_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct RestApi {
    client: reqwest::Client,
    user_agent: String,
    api_url: String,
    api_version: u8,
    pub(crate) token: Arc<RwLock<BearerToken>>,
    max_retries: u32,
    retry_base_delay: Duration,
    max_retry_after: Duration,
}

impl RestApi {
    /// Returns a `RestApiBuilder`. Wrapper around `RestApiBuilder::new()`.
    pub fn builder<S: Into<String>>(api_url: S) -> Result<RestApiBuilder, RestApiError> {
        RestApiBuilder::new(api_url)
    }

    /// Returns the user agent
    pub fn user_agent(&self) -> &str {
        &self.user_agent
    }

    /// Returns the API version
    pub const fn api_version(&self) -> u8 {
        self.api_version
    }

    /// Returns a `RequestBuilder` for a Wikibase REST API request
    /// # Errors
    /// Returns an error if the headers cannot be created
    pub async fn wikibase_request_builder<S: Into<String>>(
        &self,
        path: S,
        params: HashMap<String, String>,
        method: reqwest::Method,
    ) -> Result<reqwest::RequestBuilder, RestApiError> {
        let mut headers = self.headers().await?;
        headers.insert(reqwest::header::ACCEPT, "application/json".parse()?);
        match method {
            reqwest::Method::GET => {}
            reqwest::Method::PATCH => {
                headers.insert(
                    reqwest::header::CONTENT_TYPE,
                    reqwest::header::HeaderValue::from_static("application/json-patch+json"),
                );
            }
            _ => {
                headers.insert(
                    reqwest::header::CONTENT_TYPE,
                    reqwest::header::HeaderValue::from_static("application/json"),
                );
            }
        }
        let wikibase_path = format!("{}{}", self.wikibase_root(), path.into());
        self.request_builder(&wikibase_path, headers, params, method)
    }

    /// Returns a `RestApi` instance for Wikidata
    pub fn wikidata() -> Result<RestApi, RestApiError> {
        RestApi::builder("https://www.wikidata.org/w/rest.php")?.build()
    }

    /// Executes a `reqwest::Request` with automatic retry on 429 and 5xx errors.
    /// Respects `Retry-After` headers when present.
    ///
    /// If the bearer token is due for renewal it is renewed first, and the request is
    /// (re-)stamped with the current access token, so a request built before a renewal
    /// never goes out with a stale token.
    /// # Errors
    /// Returns an error if all retry attempts fail
    pub async fn execute(
        &self,
        mut request: reqwest::Request,
    ) -> Result<reqwest::Response, RestApiError> {
        self.ensure_token_fresh(request.method()).await?;
        self.stamp_access_token(request.headers_mut()).await?;

        let mut attempt = 0;
        loop {
            // Clone for a possible retry. If the body isn't cloneable (e.g. a stream),
            // we can only send it once — execute the original and return its result.
            let Some(req) = request.try_clone() else {
                return Ok(self.client.execute(request).await?);
            };
            let response = self.client.execute(req).await?;
            if !Self::is_retryable(response.status()) {
                return Ok(response);
            }
            if attempt >= self.max_retries {
                return Err(RestApiError::from_response(response).await);
            }
            tokio::time::sleep(self.retry_delay(&response, attempt)).await;
            attempt += 1;
        }
    }

    fn is_retryable(status: reqwest::StatusCode) -> bool {
        status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
    }

    /// Sets the `Authorization` header from the current access token, if there is one.
    async fn stamp_access_token(&self, headers: &mut HeaderMap) -> Result<(), RestApiError> {
        if let Some(value) = Self::authorization_value(&*self.token.read().await)? {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        Ok(())
    }

    fn authorization_value(
        token: &BearerToken,
    ) -> Result<Option<reqwest::header::HeaderValue>, RestApiError> {
        token
            .get()
            .as_ref()
            .map(|access_token| format!("Bearer {access_token}").parse())
            .transpose()
            .map_err(RestApiError::from)
    }

    /// Renews the bearer token if the request requires it. Uses a read lock for the common
    /// case (GETs, or a token that is still fresh) and only escalates to a write lock — with a
    /// re-check — when a renewal is actually due, so concurrent requests don't serialize.
    async fn ensure_token_fresh(&self, method: &reqwest::Method) -> Result<(), RestApiError> {
        if !self.token.read().await.needs_renewal(method) {
            return Ok(());
        }
        let mut token = self.token.write().await;
        if token.needs_renewal(method) {
            token.renew_access_token(self).await?;
        }
        Ok(())
    }

    /// Calculates the delay before retrying. Honors `Retry-After` (both delta-seconds and
    /// HTTP-date forms), capped at `max_retry_after`; otherwise uses jittered exponential backoff.
    fn retry_delay(&self, response: &reqwest::Response, attempt: u32) -> Duration {
        if let Some(retry_after) = Self::retry_after(response) {
            return retry_after.min(self.max_retry_after);
        }
        self.backoff_with_jitter(attempt)
    }

    /// Parses a `Retry-After` header, supporting both delta-seconds and HTTP-date forms.
    fn retry_after(response: &reqwest::Response) -> Option<Duration> {
        let value = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)?
            .to_str()
            .ok()?;
        if let Ok(seconds) = value.parse::<u64>() {
            return Some(Duration::from_secs(seconds));
        }
        let when = httpdate::parse_http_date(value).ok()?;
        when.duration_since(SystemTime::now()).ok()
    }

    /// Exponential backoff with ±25% jitter, capped at `max_retry_after`.
    /// Jitter avoids synchronized retry storms when many clients back off together.
    fn backoff_with_jitter(&self, attempt: u32) -> Duration {
        let multiplier = 2_u32.saturating_pow(attempt.min(16));
        let base = self
            .retry_base_delay
            .saturating_mul(multiplier)
            .min(self.max_retry_after);
        let factor = 0.75 + Self::jitter_fraction() * 0.5; // [0.75, 1.25)
        base.mul_f64(factor)
    }

    /// A pseudo-random fraction in [0, 1) derived from the current time. Good enough for
    /// jitter; deliberately dependency-free (no `rand`).
    fn jitter_fraction() -> f64 {
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        f64::from(nanos % 1000) / 1000.0
    }

    /// Executes a request and returns the parsed JSON body. Any non-success status
    /// is converted into a `RestApiError::ApiError` carrying the server error payload.
    pub(crate) async fn execute_json(
        &self,
        request: reqwest::Request,
    ) -> Result<serde_json::Value, RestApiError> {
        let response = self.execute(request).await?;
        if !response.status().is_success() {
            return Err(RestApiError::from_response(response).await);
        }
        Ok(response.json().await?)
    }

    /// Returns the `OpenAPI` JSON for the Wikibase REST API
    pub async fn get_openapi_json(&self) -> Result<serde_json::Value, RestApiError> {
        let request = self
            .wikibase_request_builder("/openapi.json", HashMap::new(), reqwest::Method::GET)
            .await?
            .build()?;
        self.execute_json(request).await
    }

    /// Returns the map of property data types to value types.
    /// Keys are data-type strings (e.g. `"wikibase-item"`); values are value-type strings
    /// (e.g. `"wikibase-entityid"`).
    /// # Errors
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_property_data_types(&self) -> Result<HashMap<String, String>, RestApiError> {
        let request = self
            .wikibase_request_builder("/property-data-types", HashMap::new(), reqwest::Method::GET)
            .await?
            .build()?;
        let map = serde_json::from_value(self.execute_json(request).await?)?;
        Ok(map)
    }

    /// Returns the API URL
    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    /// Returns the `reqwest::Client`
    pub const fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// Creates a new `RestApi` instance.
    /// Only available internally, use `RestApi::builder()` instead.
    #[allow(clippy::too_many_arguments)]
    pub(crate) const fn new(
        client: reqwest::Client,
        user_agent: String,
        api_url: String,
        api_version: u8,
        token: Arc<RwLock<BearerToken>>,
        max_retries: u32,
        retry_base_delay: Duration,
        max_retry_after: Duration,
    ) -> Self {
        Self {
            client,
            user_agent,
            api_url,
            api_version,
            token,
            max_retries,
            retry_base_delay,
            max_retry_after,
        }
    }

    /// Returns a `HeaderMap` with the user agent and `OAuth2` bearer token (if present).
    /// Only available internally.
    pub(crate) fn headers_from_token(
        &self,
        token: &BearerToken,
    ) -> Result<HeaderMap, RestApiError> {
        let mut headers = HeaderMap::new();
        headers.insert(reqwest::header::USER_AGENT, self.user_agent.parse()?);
        if let Some(value) = Self::authorization_value(token)? {
            headers.insert(reqwest::header::AUTHORIZATION, value);
        }
        Ok(headers)
    }

    pub fn token(&self) -> Arc<RwLock<BearerToken>> {
        self.token.clone()
    }

    /// Returns the maximum number of retries on 429/5xx errors.
    pub const fn max_retries(&self) -> u32 {
        self.max_retries
    }

    /// Returns the base delay for exponential backoff retries.
    pub const fn retry_base_delay(&self) -> Duration {
        self.retry_base_delay
    }

    /// Returns the maximum delay honored for a single retry (the `Retry-After` cap).
    pub const fn max_retry_after(&self) -> Duration {
        self.max_retry_after
    }

    /// Returns the root path for the Wikibase REST API, based on the version number
    fn wikibase_root(&self) -> String {
        format!("/wikibase/v{}", self.api_version)
    }

    /// Builds a `reqwest::RequestBuilder` from the method, client, path, and parameters
    fn request_builder<S: Into<String>>(
        &self,
        path: S,
        headers: HeaderMap,
        params: HashMap<String, String>,
        method: reqwest::Method,
    ) -> Result<reqwest::RequestBuilder, RestApiError> {
        let url = format!("{}{}", self.api_url, path.into());
        // Only GET carries query params; non-GET bodies are set by the caller via body_mut(),
        // so attaching an (always empty) form body here would just be overwritten.
        Ok(match method {
            reqwest::Method::GET => self.client.get(url).headers(headers).query(&params),
            reqwest::Method::POST => self.client.post(url).headers(headers),
            reqwest::Method::PATCH => self.client.patch(url).headers(headers),
            reqwest::Method::PUT => self.client.put(url).headers(headers),
            reqwest::Method::DELETE => self.client.delete(url).headers(headers),
            _ => return Err(RestApiError::UnsupportedMethod(method)),
        })
    }

    /// Returns a `HeaderMap` with the user agent and `OAuth2` bearer token (if present)
    async fn headers(&self) -> Result<HeaderMap, RestApiError> {
        let token = self.token.read().await;
        self.headers_from_token(&token)
    }

    pub(crate) const fn default_max_retries() -> u32 {
        DEFAULT_MAX_RETRIES
    }

    pub(crate) const fn default_retry_base_delay() -> Duration {
        DEFAULT_RETRY_BASE_DELAY
    }

    pub(crate) const fn default_max_retry_after() -> Duration {
        DEFAULT_MAX_RETRY_AFTER
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_get_openapi_json() {
        let expected_json = std::fs::read_to_string("test_data/openapi.json").unwrap();
        let expected_json: serde_json::Value = serde_json::from_str(&expected_json).unwrap();
        let mock_path = "/w/rest.php/wikibase/v1/openapi.json";
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path(mock_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(expected_json.clone()))
            .mount(&mock_server)
            .await;
        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .build()
            .unwrap();

        let json = api.get_openapi_json().await.unwrap();
        assert_eq!(json, expected_json);
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_get_property_data_types() {
        use std::collections::HashMap;
        let expected: HashMap<String, String> = [
            ("wikibase-item".to_string(), "wikibase-entityid".to_string()),
            ("external-id".to_string(), "string".to_string()),
        ]
        .into();
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/w/rest.php/wikibase/v1/property-data-types"))
            .respond_with(ResponseTemplate::new(200).set_body_json(&expected))
            .mount(&mock_server)
            .await;
        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .build()
            .unwrap();
        let result = api.get_property_data_types().await.unwrap();
        assert_eq!(result, expected);
    }

    #[test]
    #[cfg_attr(miri, ignore)] // TODO this should work in miri
    fn test_client() {
        let client = reqwest::Client::new();
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .with_client(client.clone())
            .build()
            .unwrap();
        assert_eq!(format!("{:?}", api.client), format!("{:?}", client));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_execute_json_error_carries_payload() {
        let mock_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/w/rest.php/wikibase/v1/property-data-types"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(serde_json::json!({"code": "bad", "message": "nope"})),
            )
            .mount(&mock_server)
            .await;
        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .build()
            .unwrap();

        // A 4xx must surface as ApiError with the server payload, not a bare Reqwest error.
        match api.get_property_data_types().await.unwrap_err() {
            RestApiError::ApiError {
                status, payload, ..
            } => {
                assert_eq!(status, 400);
                assert_eq!(payload.code(), "bad");
            }
            e => panic!("Wrong error type: {e:?}"),
        }
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_retry_on_429() {
        let mock_server = MockServer::start().await;
        let mock_path = "/w/rest.php/wikibase/v1/openapi.json";

        // First two requests return 429, third succeeds
        Mock::given(method("GET"))
            .and(path(mock_path))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "0"))
            .up_to_n_times(2)
            .mount(&mock_server)
            .await;
        Mock::given(method("GET"))
            .and(path(mock_path))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&mock_server)
            .await;

        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .with_max_retries(3)
            .with_retry_base_delay(Duration::from_millis(10))
            .build()
            .unwrap();

        let result = api.get_openapi_json().await;
        assert!(result.is_ok());
    }

    fn response_with_retry_after(value: &str) -> reqwest::Response {
        reqwest::Response::from(
            http::Response::builder()
                .status(429)
                .header("Retry-After", value)
                .body("")
                .unwrap(),
        )
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_retry_after_seconds() {
        let response = response_with_retry_after("5");
        assert_eq!(
            RestApi::retry_after(&response),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_retry_after_http_date_future() {
        // A date ~1h in the future should yield a positive, roughly-1h delay.
        let future = SystemTime::now() + Duration::from_secs(3600);
        let response = response_with_retry_after(&httpdate::fmt_http_date(future));
        let delay = RestApi::retry_after(&response).unwrap();
        assert!(delay > Duration::from_secs(3000) && delay <= Duration::from_secs(3600));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_retry_after_garbage_is_none() {
        let response = response_with_retry_after("not-a-date");
        assert_eq!(RestApi::retry_after(&response), None);
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_retry_delay_caps_retry_after() {
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .with_max_retry_after(Duration::from_secs(10))
            .build()
            .unwrap();
        // Server asks for a day; we clamp to the configured maximum.
        let response = response_with_retry_after("86400");
        assert_eq!(api.retry_delay(&response, 0), Duration::from_secs(10));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_backoff_with_jitter_bounds() {
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .with_retry_base_delay(Duration::from_secs(1))
            .build()
            .unwrap();
        // Attempt 2 => base 4s, jittered into [3s, 5s).
        let delay = api.backoff_with_jitter(2);
        assert!(delay >= Duration::from_secs(3) && delay < Duration::from_secs(5));
    }

    #[test]
    #[cfg_attr(miri, ignore)] // jitter_fraction() uses the realtime clock, unavailable under miri
    fn test_jitter_fraction_range() {
        let f = RestApi::jitter_fraction();
        assert!((0.0..1.0).contains(&f));
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_wikidata() {
        let api = RestApi::wikidata().unwrap();
        assert_eq!(api.api_url(), "https://www.wikidata.org/w/rest.php");
    }

    #[test]
    #[cfg_attr(miri, ignore)]
    fn test_max_retry_after_getter() {
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .with_max_retry_after(Duration::from_secs(30))
            .build()
            .unwrap();
        assert_eq!(api.max_retry_after(), Duration::from_secs(30));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_wikibase_request_builder_unsupported_method() {
        // HEAD falls through to the `_` arm in both matches and yields UnsupportedMethod.
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .build()
            .unwrap();
        let err = api
            .wikibase_request_builder("/x", HashMap::new(), reqwest::Method::HEAD)
            .await
            .unwrap_err();
        assert!(matches!(err, RestApiError::UnsupportedMethod(_)));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_headers_from_token_with_access_token() {
        // Covers the `Some(access_token)` branch that inserts the Authorization header.
        let api = RestApi::builder("https://test.wikidata.org/w/rest.php")
            .unwrap()
            .with_access_token("TOK")
            .build()
            .unwrap();
        let token = api.token.read().await;
        let headers = api.headers_from_token(&token).unwrap();
        assert_eq!(
            headers
                .get(reqwest::header::AUTHORIZATION)
                .unwrap()
                .to_str()
                .unwrap(),
            "Bearer TOK"
        );
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_execute_renews_token() {
        // A non-GET request with OAuth2 info triggers ensure_token_fresh's renewal path.
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/w/rest.php/oauth2/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "renewed_access",
                "refresh_token": "renewed_refresh",
                "expires_in": 3600,
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/w/rest.php/wikibase/v1/x"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&mock_server)
            .await;
        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .build()
            .unwrap();
        {
            let mut token = api.token.write().await;
            token.set_oauth2_info("id", "secret");
            token.set_tokens(None, Some("refresh".to_string()));
        }

        let request = api
            .wikibase_request_builder("/x", HashMap::new(), reqwest::Method::PUT)
            .await
            .unwrap()
            .build()
            .unwrap();
        let response = api.execute(request).await.unwrap();
        assert!(response.status().is_success());
        assert_eq!(api.token.read().await.get(), Some("renewed_access"));
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_execute_sends_renewed_token() {
        // A request built *before* the renewal must still go out with the renewed token.
        use wiremock::matchers::header;
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/w/rest.php/oauth2/access_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "fresh",
                "refresh_token": "refresh2",
                "expires_in": 3600,
            })))
            .mount(&mock_server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/w/rest.php/wikibase/v1/x"))
            .and(header("Authorization", "Bearer fresh"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .expect(1)
            .mount(&mock_server)
            .await;
        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .build()
            .unwrap();
        {
            let mut token = api.token.write().await;
            token.set_oauth2_info("id", "secret");
            token.set_tokens(Some("stale".to_string()), Some("refresh".to_string()));
        }

        let request = api
            .wikibase_request_builder("/x", HashMap::new(), reqwest::Method::PUT)
            .await
            .unwrap()
            .build()
            .unwrap();
        assert_eq!(request.headers()["Authorization"], "Bearer stale");
        let response = api.execute(request).await.unwrap();
        assert!(response.status().is_success());
    }

    #[tokio::test]
    #[cfg_attr(miri, ignore)]
    async fn test_retry_exhausted() {
        let mock_server = MockServer::start().await;
        let mock_path = "/w/rest.php/wikibase/v1/openapi.json";

        Mock::given(method("GET"))
            .and(path(mock_path))
            .respond_with(ResponseTemplate::new(500))
            .mount(&mock_server)
            .await;

        let api = RestApi::builder(&(mock_server.uri() + "/w/rest.php"))
            .unwrap()
            .with_max_retries(1)
            .with_retry_base_delay(Duration::from_millis(10))
            .build()
            .unwrap();

        let result = api.get_openapi_json().await;
        match result.unwrap_err() {
            RestApiError::ApiError { status, .. } => assert_eq!(status, 500),
            e => panic!("Wrong error type: {e:?}"),
        }
    }
}
