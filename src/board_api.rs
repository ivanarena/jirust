//! Approved Jira Software, image and read-only metadata bridges. Existing acli authentication is reused;
//! OAuth login/refresh stays in acli. Never serialize or debug credentials.
use crate::{
    data::{self, Ticket},
    workspace::Workspace,
};
use anyhow::{Context, Result, bail, ensure};
use directories::BaseDirs;
use flate2::read::GzDecoder;
use reqwest::{Client, Method, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{io::Read, process::Stdio, time::Duration};
use tokio::{process::Command, sync::Semaphore, time::timeout};

#[derive(Clone, Deserialize, PartialEq, Eq)]
struct Profile {
    site: String,
    cloud_id: String,
    account_id: String,
    email: String,
    auth_type: String,
}
#[derive(Deserialize)]
struct CliConfig {
    current_profile: String,
    profiles: Vec<Profile>,
}
impl Profile {
    fn is_oauth(&self) -> bool {
        matches!(self.auth_type.as_str(), "oauth" | "oauth_global")
    }
    fn keyring_username(&self) -> String {
        format!(
            "{}:{}:{}",
            if self.auth_type == "oauth_global" {
                "oauth"
            } else {
                "jira"
            },
            self.cloud_id,
            self.account_id
        )
    }
}
fn cli_profile(file: &str) -> Result<Profile> {
    let dirs = BaseDirs::new().context("No home directory")?;
    let mut paths = vec![dirs.home_dir().join(".config/acli").join(file)];
    let native = dirs.config_dir().join("acli").join(file);
    if !paths.contains(&native) {
        paths.push(native);
    }
    // acli versions can use ~/.config or the native platform config location.
    // Do not silently select a stale account if both locations exist.
    read_profiles(&paths)
}
fn read_profiles(paths: &[std::path::PathBuf]) -> Result<Profile> {
    let mut selected: Option<Profile> = None;
    for path in paths {
        let mut file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => bail!("Cannot read existing acli profile metadata"),
        };
        let mut bytes = Vec::new();
        (&mut file)
            .take(1024 * 1024)
            .read_to_end(&mut bytes)
            .context("Cannot read existing acli profile metadata")?;
        ensure!(bytes.len() < 1024 * 1024, "acli metadata is too large");
        let options = serde_saphyr::options! {
            reject_unsupported_tags: true,
            with_snippet: false,
            budget: serde_saphyr::budget! {
                max_depth: 16, flow_nesting_limit: 16, max_documents: 1,
                max_nodes: 20_000, max_events: 50_000, max_aliases: 64, max_anchors: 64,
                max_total_scalar_bytes: 2 * 1024 * 1024,
                max_recorded_anchor_bytes: 2 * 1024 * 1024,
            },
            alias_limits: serde_saphyr::alias_limits! {
                max_total_replayed_events: 20_000, max_replay_stack_depth: 16,
                max_alias_expansions_per_anchor: 64,
            },
        };
        let c: CliConfig = serde_saphyr::from_slice_with_options(&bytes, options)
            .map_err(|_| anyhow::anyhow!("Invalid acli profile metadata"))?;
        let active = c
            .profiles
            .into_iter()
            .find(|p| format!("{}:{}", p.cloud_id, p.account_id) == c.current_profile)
            .context("No current acli Jira profile")?;
        if let Some(previous) = &selected {
            ensure!(
                previous == &active,
                "Conflicting acli profiles in standard/native config directories; resolve stale metadata before using Jirust"
            );
        }
        selected = Some(active);
    }
    selected.context("No acli profile metadata; authenticate first with jirust auth")
}
fn profile() -> Result<Profile> {
    let p = cli_profile("jira_config.yaml")?;
    if p.auth_type == "oauth_global" {
        let global = cli_profile("global_auth_config.yaml")?;
        ensure!(
            global.cloud_id == p.cloud_id
                && global.account_id == p.account_id
                && global.site == p.site
                && global.email == p.email
                && global.auth_type == "oauth",
            "Global OAuth/Jira identities differ; select the same account/site in acli and restart jirust"
        );
    }
    Ok(p)
}
pub(crate) fn check_environment(credentials: &crate::environment::Credentials) -> Result<()> {
    let current = profile()?;
    ensure!(
        current.site == credentials.site && current.email.eq_ignore_ascii_case(&credentials.email),
        "Local environment and acli account/site differ; run jirust auth with this environment, then restart"
    );
    Ok(())
}
fn validate_profile(p: &Profile) -> Result<()> {
    ensure!(
        !p.cloud_id.is_empty()
            && p.cloud_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "Invalid cloud identifier"
    );
    let site = Url::parse(&format!("https://{}", p.site))
        .map_err(|_| anyhow::anyhow!("Invalid acli site"))?;
    ensure!(
        site.host_str()
            .is_some_and(|h| h.ends_with(".atlassian.net"))
            && site.username().is_empty()
            && site.password().is_none()
            && site.path() == "/"
            && site.query().is_none()
            && site.fragment().is_none()
            && site.port().is_none(),
        "Expected an Atlassian Cloud site"
    );
    Ok(())
}
async fn profile_credential(
    p: &Profile,
    credentials: Option<&std::sync::Arc<crate::environment::Credentials>>,
) -> Result<String> {
    if let Some(c) = credentials {
        return Ok(c.token.clone());
    }
    ensure!(
        cfg!(target_os = "linux"),
        "Keyring fallback is Linux-only; configure JIRA_URL, JIRA_EMAIL and JIRA_API_TOKEN in a private local env file on macOS"
    );
    let mut command = Command::new("secret-tool");
    command
        .args([
            "lookup",
            "service",
            "acli",
            "username",
            &p.keyring_username(),
        ])
        .stdin(Stdio::null());
    let (status, stdout) = timeout(
        Duration::from_secs(10),
        crate::process::output(command, 1024 * 1024, crate::limits::STDERR_BYTES),
    )
    .await
    .context("Keyring lookup timed out")?
    .context("Install secret-tool to reuse the acli Linux keyring")?;
    ensure!(
        status.success() && !stdout.is_empty(),
        "Cannot access current acli keyring credential"
    );
    decode_credential(&stdout, p.is_oauth())
}
/// Approved read-only attachment-content and field/project-status metadata bridge.
/// Never follows redirects or external media links, or sends credentials to a CDN.
pub struct ImageApi {
    profile: Profile,
    credentials: Option<std::sync::Arc<crate::environment::Credentials>>,
    client: Client,
    slots: Semaphore,
}
impl ImageApi {
    pub fn new(
        credentials: Option<std::sync::Arc<crate::environment::Credentials>>,
    ) -> Result<Self> {
        if let Some(c) = &credentials {
            check_environment(c)?;
        }
        let p = profile()?;
        validate_profile(&p)?;
        Ok(Self {
            profile: p,
            credentials,
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(45))
                .build()?,
            slots: Semaphore::new(2),
        })
    }
    pub fn check_identity(&self) -> Result<()> {
        ensure!(
            profile()? == self.profile,
            "Jira account/site/authentication changed; restart jirust"
        );
        Ok(())
    }
    fn origin(&self) -> String {
        if self.credentials.is_none() && self.profile.is_oauth() {
            format!(
                "https://api.atlassian.com/ex/jira/{}",
                self.profile.cloud_id
            )
        } else {
            format!("https://{}", self.profile.site)
        }
    }
    pub async fn estimate_fields(&self) -> Result<Vec<String>> {
        let url = Url::parse(&format!("{}/rest/api/3/field", self.origin()))
            .map_err(|_| anyhow::anyhow!("Invalid field metadata URL"))?;
        crate::estimates::fields(&self.metadata(url).await?)
    }
    fn project_statuses_url(&self, project: &str) -> Result<Url> {
        ensure!(
            crate::statuses::valid_project(project),
            "Invalid project key for status metadata"
        );
        Url::parse(&format!(
            "{}/rest/api/3/project/{project}/statuses",
            self.origin()
        ))
        .map_err(|_| anyhow::anyhow!("Invalid project status metadata URL"))
    }
    pub async fn project_statuses(&self, project: &str) -> Result<Vec<String>> {
        let url = self.project_statuses_url(project)?;
        crate::statuses::project_names(&self.metadata(url).await?)
    }
    async fn metadata(&self, url: Url) -> Result<Value> {
        let _permit = self.slots.acquire().await?;
        self.check_identity()?;
        let token = profile_credential(&self.profile, self.credentials.as_ref()).await?;
        let request = self
            .client
            .get(url)
            .header("Accept", "application/json")
            .header("Cache-Control", "no-cache");
        let request = if self.credentials.is_none() && self.profile.is_oauth() {
            request.bearer_auth(token)
        } else {
            request.basic_auth(&self.profile.email, Some(token))
        };
        let mut response = request
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("Jira metadata request failed (details redacted)"))?;
        ensure!(
            response.status().as_u16() == 200,
            "Jira metadata HTTP {} (details redacted)",
            response.status().as_u16()
        );
        ensure!(
            response
                .content_length()
                .is_none_or(|n| n <= 2 * 1024 * 1024),
            "Jira metadata exceeds limit"
        );
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Jira metadata response interrupted"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= 2 * 1024 * 1024,
                "Jira metadata exceeds limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        self.check_identity()?;
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid Jira metadata JSON"))
    }
    fn url(&self, id: &str) -> Result<Url> {
        ensure!(crate::images::valid_id(id), "Invalid image attachment ID");
        let origin = if self.credentials.is_none() && self.profile.is_oauth() {
            format!(
                "https://api.atlassian.com/ex/jira/{}",
                self.profile.cloud_id
            )
        } else {
            format!("https://{}", self.profile.site)
        };
        Ok(Url::parse(&format!(
            "{origin}/rest/api/3/attachment/content/{id}?redirect=false"
        ))?)
    }
    fn image_request(&self, id: &str) -> Result<reqwest::RequestBuilder> {
        // Jira's binary resource can negotiate through a JSON REST layer: a
        // raster-only Accept list yields 406. Validate MIME/bytes AFTER receipt.
        Ok(self
            .client
            .get(self.url(id)?)
            .header(reqwest::header::ACCEPT, "*/*"))
    }
    pub fn browse_base(&self) -> Option<crate::links::BrowseBase> {
        crate::links::BrowseBase::parse(&format!("https://{}", self.profile.site)).ok()
    }
    pub async fn download(&self, attachment: &crate::data::Attachment) -> Result<Vec<u8>> {
        crate::images::validate_attachment(attachment)?;
        let _permit = self.slots.acquire().await?;
        self.check_identity()?;
        let token = profile_credential(&self.profile, self.credentials.as_ref()).await?;
        let request = self.image_request(&attachment.id)?;
        let request = if self.credentials.is_none() && self.profile.is_oauth() {
            request.bearer_auth(token)
        } else {
            request.basic_auth(&self.profile.email, Some(token))
        };
        let response = request.send().await.map_err(|_| {
            anyhow::anyhow!("Image download failed or timed out (details redacted)")
        })?;
        crate::images::response_bytes(response).await
    }
}
pub struct BoardApi {
    pub id: u64,
    profile: Profile,
    credentials: Option<std::sync::Arc<crate::environment::Credentials>>,
    client: Client,
    slots: Semaphore,
}
impl BoardApi {
    pub fn new(id: u64) -> Result<Self> {
        Self::with_credentials(id, None)
    }
    pub fn with_credentials(
        id: u64,
        credentials: Option<std::sync::Arc<crate::environment::Credentials>>,
    ) -> Result<Self> {
        if let Some(c) = &credentials {
            check_environment(c)?;
        }
        ensure!(id > 0, "Board ID must be positive");
        let p = profile()?;
        validate_profile(&p)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(45))
            .build()?;
        Ok(Self {
            id,
            profile: p,
            credentials,
            client,
            slots: Semaphore::new(2),
        })
    }
    pub fn check_identity(&self) -> Result<()> {
        ensure!(
            profile()? == self.profile,
            "Jira account/site/authentication changed; restart jirust"
        );
        Ok(())
    }
    pub fn browse_base(&self) -> Option<crate::links::BrowseBase> {
        crate::links::BrowseBase::parse(&format!("https://{}", self.profile.site)).ok()
    }
    pub fn cache_identity(&self) -> String {
        format!(
            "board-api-v2:{}:{}:{}",
            self.profile.cloud_id, self.profile.account_id, self.id
        )
    }
    pub(crate) fn uses_oauth(&self) -> bool {
        self.credentials.is_none() && self.profile.is_oauth()
    }
    async fn credential(&self) -> Result<String> {
        self.check_identity()?;
        profile_credential(&self.profile, self.credentials.as_ref()).await
    }
    fn url(&self, endpoint: &str) -> Result<Url> {
        let origin = if self.uses_oauth() {
            format!(
                "https://api.atlassian.com/ex/jira/{}",
                self.profile.cloud_id
            )
        } else {
            format!("https://{}", self.profile.site)
        };
        let path = if endpoint.starts_with("greenhopper/1.0/") {
            format!("/rest/{endpoint}")
        } else {
            format!("/rest/agile/1.0/{endpoint}")
        };
        Ok(Url::parse(&format!("{origin}{path}"))?)
    }
    async fn request(
        &self,
        method: Method,
        endpoint: &str,
        query: &[(&str, String)],
        body: Option<Value>,
    ) -> Result<Value> {
        let _permit = self.slots.acquire().await?;
        let token = self.credential().await?;
        let mut request = self
            .client
            .request(method.clone(), self.url(endpoint)?)
            .query(query)
            .header("Accept", "application/json");
        if method == Method::GET {
            request = request.header("Cache-Control", "no-cache");
        }
        request = if self.uses_oauth() {
            request.bearer_auth(token)
        } else {
            request.basic_auth(&self.profile.email, Some(token))
        };
        if let Some(body) = body {
            request = request.json(&body)
        }
        // Never retry a write, redirect an authenticated request, or log headers/body.
        let mut response = request.send().await.map_err(|_| {
            anyhow::anyhow!("Board API request failed or timed out; reload before retrying a move")
        })?;
        let status = response.status();
        if !status.is_success() {
            if status.as_u16() == 401 || status.as_u16() == 403 {
                bail!(
                    "Board API authorization failed (HTTP {}). Existing OAuth may lack Jira Software scopes; use acli authentication with an API token without scopes",
                    status.as_u16()
                )
            }
            bail!(
                "Board API HTTP {}; reload before retrying a move",
                status.as_u16()
            )
        }
        if method == Method::POST {
            ensure!(
                status.as_u16() == 204,
                "Unexpected move response; outcome unknown. Reload before retrying."
            );
            return Ok(Value::Null);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| anyhow::anyhow!("Board API response interrupted"))?
        {
            ensure!(
                bytes.len() + chunk.len() <= 32 * 1024 * 1024,
                "Board API response exceeds limit"
            );
            bytes.extend_from_slice(&chunk);
        }
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("Invalid Board API JSON"))
    }
    async fn issues(
        &self,
        endpoint: &str,
        jql: &str,
        estimate_fields: &[String],
    ) -> Result<Vec<Ticket>> {
        ensure!(
            estimate_fields
                .iter()
                .all(|f| crate::estimates::valid_field(f)),
            "Invalid estimate field metadata"
        );
        let mut fields =
            "summary,status,assignee,reporter,priority,issuetype,labels,description,parent"
                .to_owned();
        for id in estimate_fields {
            fields.push(',');
            fields.push_str(id);
        }
        let mut all = Vec::new();
        let mut encoded_bytes = 0usize;
        let mut start = 0usize;
        loop {
            let v = self
                .request(
                    Method::GET,
                    endpoint,
                    &[
                        ("startAt", start.to_string()),
                        ("maxResults", "100".into()),
                        ("jql", jql.into()),
                        ("fields", fields.clone()),
                    ],
                    None,
                )
                .await?;
            let mut page: Vec<Ticket> =
                serde_json::from_value(v["issues"].clone()).map_err(|_| {
                    anyhow::anyhow!("Missing or invalid Board API issue page (content suppressed)")
                })?;
            for t in &mut page {
                ensure!(
                    t.fields.is_object(),
                    "Board API returned invalid issue fields"
                );
                // Requested-but-absent parent means no relationship; explicitly
                // clear an old cached epic instead of retaining it.
                if t.fields.get("parent").is_none() {
                    t.fields["parent"] = Value::Null;
                }
                t.estimate_fields = estimate_fields.to_vec();
            }
            ensure!(
                crate::workspace::valid_items(&page),
                "Board API returned invalid or duplicate keys"
            );
            let count = page.len();
            encoded_bytes = encoded_bytes.saturating_add(crate::limits::tickets(&page)?);
            ensure!(
                encoded_bytes <= crate::limits::WORKSPACE_BYTES
                    && all.len().saturating_add(count) <= crate::limits::RECORDS,
                "Board dataset exceeds resource limits; narrow the scope"
            );
            all.extend(page);
            start += count;
            if v["isLast"].as_bool() == Some(true)
                || v["total"]
                    .as_u64()
                    .is_some_and(|total| start as u64 >= total)
            {
                break;
            }
            ensure!(
                count > 0 && start < 100000,
                "Board API pagination did not finish"
            );
        }
        ensure!(
            crate::workspace::valid_items(&all)
                && all
                    .iter()
                    .map(|t| &t.key)
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == all.len(),
            "Board changed during pagination; refresh again"
        );
        Ok(all)
    }
    pub async fn workspace(&self, scope: &str, estimate_fields: &[String]) -> Result<Workspace> {
        self.workspace_progress(scope, estimate_fields, &|_| {})
            .await
    }
    async fn verified_membership(&self, base: &str) -> Result<BoardMembership> {
        // The public /board/issue resource is the whole saved-filter scope,
        // NOT membership in a team-managed page's Board section. Read the
        // actual manual issue-list and configured completed-item cutoff from
        // Jira's read-only web-board metadata, then hydrate/order with Rank.
        let query = [("rapidViewId", self.id.to_string())];
        let (model, plan) = tokio::try_join!(
            self.request(
                Method::GET,
                "greenhopper/1.0/rapidviewconfig/editmodel.json",
                &query,
                None
            ),
            self.request(
                Method::GET,
                "greenhopper/1.0/xboard/plan/backlog/data",
                &query,
                None
            )
        )?;
        ensure!(
            model["id"].as_u64() == Some(self.id),
            "Board metadata identity mismatch"
        );
        let membership = membership_query(&model, &plan, base)?;
        let board_endpoint = format!("board/{}/issue", self.id);
        // Jira can retain deleted/inaccessible IDs in the manual list after
        // omitting their records. Ignore them ONLY if the board resource proves
        // they cannot be returned in this scope. Never infer their done marker.
        for ids in membership.missing.chunks(100) {
            let page = self
                .request(
                    Method::GET,
                    &board_endpoint,
                    &missing_membership_parameters(base, ids),
                    None,
                )
                .await?;
            confirm_unavailable_membership(&page)?;
        }
        Ok(membership)
    }
    pub async fn workspace_progress(
        &self,
        scope: &str,
        estimate_fields: &[String],
        report: &(impl Fn(crate::refresh::Stage) + Send + Sync),
    ) -> Result<Workspace> {
        let (base, _) = crate::config::split_order(scope);
        let jql = format!("({base}) ORDER BY Rank ASC");
        let membership = self.verified_membership(base).await?;
        let board_endpoint = format!("board/{}/issue", self.id);
        let backlog_endpoint = format!("board/{}/backlog", self.id);
        report(crate::refresh::Stage::Tickets);
        let (board, backlog) = tokio::try_join!(
            async {
                match membership.query {
                    Some(q) => self.issues(&board_endpoint, &q, estimate_fields).await,
                    None => Ok(Vec::new()),
                }
            },
            self.issues(&backlog_endpoint, &jql, estimate_fields)
        )?;
        merge_membership(board, backlog)
    }
    pub async fn move_ticket(&self, key: &str, to_board: bool) -> Result<()> {
        data::require_key(key)?;
        // Read the actual Board bottom, not a filtered/local sort or the whole
        // saved-filter scope. Rank and membership change in the SAME single POST.
        let after = if to_board {
            let membership = self.verified_membership(&format!("key != {key}")).await?;
            match board_bottom_parameters(&membership) {
                Some(query) => {
                    let page = self
                        .request(
                            Method::GET,
                            &format!("board/{}/issue", self.id),
                            &query,
                            None,
                        )
                        .await?;
                    board_bottom_key(&page, key)?
                }
                None => None, // Empty Board: no rank anchor is needed.
            }
        } else {
            None
        };
        let (endpoint, payload) = move_request(self.id, key, to_board, after.as_deref())?;
        self.request(Method::POST, &endpoint, &[], Some(payload))
            .await?;
        Ok(())
    }
}
/// Derive visibility from actual issue-list membership and Jira's configured
/// cutoff. Evaluate `updated` in JQL on the SERVER, not against a local clock.
/// This read-only web metadata is version-sensitive: fail closed on unknown
/// shapes/strategies rather than substitute guessed statuses or all project work.
struct BoardMembership {
    query: Option<String>,
    missing: Vec<u64>,
}
fn missing_membership_parameters(base: &str, ids: &[u64]) -> Vec<(&'static str, String)> {
    let ids = ids.iter().map(u64::to_string).collect::<Vec<_>>().join(",");
    vec![
        ("jql", format!("({base}) AND issue IN ({ids})")),
        // Strict JQL validation rejects deleted IDs with HTTP 400. Disabling
        // validation does not broaden this numeric-ID intersection or permissions.
        ("validateQuery", "false".into()),
        ("fields", "status".into()),
        ("startAt", "0".into()),
        ("maxResults", "1".into()),
    ]
}
fn confirm_unavailable_membership(page: &Value) -> Result<()> {
    ensure!(
        page["issues"].as_array().is_some_and(Vec::is_empty) && page["total"].as_u64() == Some(0),
        "Incomplete Board membership records; cannot verify missing tickets are unavailable"
    );
    Ok(())
}
fn membership_query(model: &Value, plan: &Value, base: &str) -> Result<BoardMembership> {
    ensure!(
        model["isSimpleBoard"].as_bool() == Some(true)
            && model["backlogStrategy"].as_str() == Some("ISSUE_LIST"),
        "Unsupported Board strategy; exact issue-list membership is required"
    );
    // Jira Cloud stopped sending `isTruncated`; `isIssueLimitExceeded` remains
    // the authoritative limit marker. A present marker must still be `false`.
    let truncated = plan.get("isTruncated").map_or(Some(false), Value::as_bool);
    ensure!(
        truncated == Some(false) && plan["isIssueLimitExceeded"].as_bool() == Some(false),
        "Board membership response is truncated"
    );
    ensure!(
        model["boardIssueList"]["key"].as_str().is_some()
            && model["boardIssueList"]["key"] == plan["workViewIssueListKey"],
        "Board issue-list identity mismatch"
    );
    fn id(v: &Value) -> Result<u64> {
        let n = v
            .as_u64()
            .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            .context("Invalid Board membership ID")?;
        ensure!(n > 0, "Invalid Board membership ID");
        Ok(n)
    }
    let ids: std::collections::HashSet<u64> = plan["boardIssueIds"]
        .as_array()
        .context("Missing Board membership IDs")?
        .iter()
        .map(id)
        .collect::<Result<_>>()?;
    let issues = plan["issues"]
        .as_array()
        .context("Missing Board issue-list records")?;
    let mut active = Vec::new();
    let mut done = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for issue in issues {
        let n = id(&issue["id"])?;
        if !ids.contains(&n) {
            continue;
        }
        ensure!(seen.insert(n), "Duplicate Board membership record");
        if issue["done"]
            .as_bool()
            .context("Missing Board completion marker")?
        {
            done.push(n.to_string());
        } else {
            active.push(n.to_string());
        }
    }
    let mut missing: Vec<_> = ids.difference(&seen).copied().collect();
    missing.sort_unstable();
    let mut clauses = Vec::new();
    if !active.is_empty() {
        clauses.push(format!("issue IN ({})", active.join(",")));
    }
    if !done.is_empty() {
        let cutoff = model["oldDoneIssuesCutoff"]
            .as_str()
            .context("Missing completed-issue visibility policy")?;
        ensure!(
            cutoff
                .strip_prefix('-')
                .and_then(|s| s.strip_suffix('d'))
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|days| days > 0 && days <= 36500),
            "Unsupported completed-issue visibility policy"
        );
        clauses.push(format!(
            "(issue IN ({}) AND updated >= {cutoff})",
            done.join(",")
        ));
    }
    let query = (!clauses.is_empty())
        .then(|| format!("({base}) AND ({}) ORDER BY Rank ASC", clauses.join(" OR ")));
    Ok(BoardMembership { query, missing })
}
fn decode_credential(bytes: &[u8], oauth: bool) -> Result<String> {
    ensure!(bytes.len() < 1024 * 1024, "Credential envelope too large");
    let mut decoded = Vec::new();
    if bytes.starts_with(&[0x1f, 0x8b]) {
        GzDecoder::new(bytes)
            .take(1024 * 1024)
            .read_to_end(&mut decoded)
            .map_err(|_| anyhow::anyhow!("Invalid compressed acli credential"))?;
    } else {
        decoded.extend_from_slice(bytes)
    }
    let text = std::str::from_utf8(&decoded)
        .map_err(|_| anyhow::anyhow!("Unsupported acli credential encoding"))?
        .trim();
    let token = if let Ok(v) = serde_json::from_str::<Value>(text) {
        let keys: &[&str] = if oauth {
            &["access_token"]
        } else {
            &["api_token", "token", "access_token"]
        };
        keys.iter()
            .find_map(|key| v[*key].as_str())
            .context("Unsupported acli credential envelope")?
            .to_owned()
    } else {
        ensure!(!oauth, "Unsupported OAuth credential envelope");
        text.to_owned()
    };
    ensure!(
        !token.is_empty() && token.len() <= 16384 && token.bytes().all(|b| b.is_ascii_graphic()),
        "Invalid credential value"
    );
    Ok(token)
}
fn board_bottom_parameters(membership: &BoardMembership) -> Option<Vec<(&'static str, String)>> {
    let (base, _) = crate::config::split_order(membership.query.as_deref()?);
    Some(vec![
        ("jql", format!("{base} ORDER BY Rank DESC")),
        ("fields", "key".into()),
        ("startAt", "0".into()),
        ("maxResults", "1".into()),
    ])
}
fn board_bottom_key(page: &Value, moving: &str) -> Result<Option<String>> {
    let issues = page["issues"]
        .as_array()
        .context("Missing Board bottom records; move cancelled")?;
    let total = page["total"]
        .as_u64()
        .context("Missing Board bottom count; move cancelled")?;
    if issues.is_empty() && total == 0 {
        return Ok(None);
    }
    ensure!(
        issues.len() == 1 && total > 0,
        "Incomplete Board bottom response; move cancelled"
    );
    let key = issues[0]["key"]
        .as_str()
        .context("Missing Board bottom key; move cancelled")?;
    data::require_key(key)?;
    ensure!(key != moving, "Invalid Board rank anchor; move cancelled");
    Ok(Some(key.to_owned()))
}
fn move_request(
    id: u64,
    key: &str,
    to_board: bool,
    after: Option<&str>,
) -> Result<(String, Value)> {
    ensure!(id > 0, "Invalid board ID");
    data::require_key(key)?;
    let endpoint = if to_board {
        format!("board/{id}/issue")
    } else {
        format!("backlog/{id}/issue")
    };
    let mut payload = json!({"issues":[key]});
    if let Some(after) = after {
        data::require_key(after)?;
        ensure!(to_board && after != key, "Invalid Board rank anchor");
        payload["rankAfterIssue"] = json!(after);
    }
    Ok((endpoint, payload))
}
fn merge_membership(board: Vec<Ticket>, backlog: Vec<Ticket>) -> Result<Workspace> {
    let backlog_keys: std::collections::HashSet<_> =
        backlog.iter().map(|t| t.key.clone()).collect();
    // With explicit manual membership, overlap means the resources changed
    // during this read. Keep the previous snapshot, never guess a section.
    ensure!(
        !board.iter().any(|t| backlog_keys.contains(&t.key)),
        "Board/Backlog membership changed during fetch; refresh again"
    );
    let board: Vec<_> = board.into_iter().filter(Ticket::backlog_ticket).collect();
    let membership = board.iter().map(|t| t.key.clone()).collect();
    let mut items = board;
    items.extend(backlog.into_iter().filter(Ticket::backlog_ticket));
    let mut w = Workspace {
        items,
        board: Some(membership),
        complete: true,
        synced_at: crate::config::now(),
        ..Default::default()
    };
    crate::limits::tickets(&w.items)?;
    crate::limits::size(&w, crate::limits::WORKSPACE_BYTES)?;
    w.reindex();
    Ok(w)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn yaml_profiles_preserve_quoted_ids_oauth_and_anchors_but_reject_includes_duplicates_and_bad_types()
     {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("profile.yaml");
        let valid = "current_profile: 'cloud:alex'\nprofiles:\n - &selected\n   site: example.atlassian.net\n   cloud_id: 'cloud'\n   account_id: 'alex'\n   email: 'alex@example.com'\n   auth_type: oauth\n";
        std::fs::write(&p, valid).unwrap();
        let profile = read_profiles(std::slice::from_ref(&p)).unwrap();
        assert!(profile.is_oauth());
        assert_eq!(profile.keyring_username(), "jira:cloud:alex");
        for bad in [
            valid.replace("'alex@example.com'", "!include /not-read"),
            valid.replace(
                "auth_type: oauth",
                "auth_type: oauth\n   auth_type: api_token",
            ),
            valid.replace("'alex@example.com'", "[SYNTHETIC_ONLY]"),
            format!("{valid}\n---\n{valid}"),
            format!(
                "{valid}\nignored: {}SYNTHETIC_ONLY{}",
                "[".repeat(40),
                "]".repeat(40)
            ),
        ] {
            std::fs::write(&p, bad).unwrap();
            let error = format!(
                "{:#}",
                read_profiles(std::slice::from_ref(&p)).err().unwrap()
            );
            assert!(!error.contains("SYNTHETIC_ONLY"));
        }
    }
    #[test]
    fn cli_metadata_supports_native_and_standard_paths_without_guessing_identity() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("standard.yaml");
        let native = dir.path().join("native.yaml");
        let data = "current_profile: cloud:alex\nprofiles:\n  - site: example.atlassian.net\n    cloud_id: cloud\n    account_id: alex\n    email: alex@example.com\n    auth_type: api_token\n";
        std::fs::write(&native, data).unwrap();
        let paths = [standard.clone(), native.clone()];
        assert_eq!(read_profiles(&paths).unwrap().site, "example.atlassian.net");
        std::fs::write(&standard, data).unwrap();
        assert!(read_profiles(&paths).is_ok());
        std::fs::write(
            &standard,
            data.replace("example.atlassian.net", "other.atlassian.net"),
        )
        .unwrap();
        assert!(read_profiles(&paths).is_err());
    }
    #[test]
    fn metadata_reader_rejects_oversized_files_and_missing_active_profile() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("profile.yaml");
        std::fs::write(&p, vec![b'a'; 1024 * 1024 + 1]).unwrap();
        assert!(read_profiles(std::slice::from_ref(&p)).is_err());
        std::fs::write(&p, "current_profile: missing\nprofiles: []\n").unwrap();
        assert!(read_profiles(&[p]).is_err());
    }
    #[test]
    fn board_membership_uses_actual_issue_list_and_configured_cutoff_not_status_names() {
        let model = json!({"isSimpleBoard":true,"backlogStrategy":"ISSUE_LIST","boardIssueList":{"key":"synthetic-list"},"oldDoneIssuesCutoff":"-7d"});
        let plan = json!({"isTruncated":false,"isIssueLimitExceeded":false,"workViewIssueListKey":"synthetic-list","boardIssueIds":["84",9],"issues":[{"id":"61","done":false},{"id":"84","done":false},{"id":"9","done":true}]});
        let membership = membership_query(&model, &plan, "project = DEV").unwrap();
        assert!(membership.missing.is_empty());
        let q = membership.query.unwrap();
        assert_eq!(
            q,
            "(project = DEV) AND (issue IN (84) OR (issue IN (9) AND updated >= -7d)) ORDER BY Rank ASC"
        );
        assert!(!q.contains("61"));
        assert!(!q.contains("status"));
        let mut bad = plan.clone();
        bad["isTruncated"] = json!(true);
        assert!(membership_query(&model, &bad, "project = DEV").is_err());
        bad["isTruncated"] = json!(null);
        assert!(membership_query(&model, &bad, "project = DEV").is_err());
        // Current Jira Cloud omits `isTruncated`; the limit marker still decides.
        let mut current = plan.clone();
        current.as_object_mut().unwrap().remove("isTruncated");
        let membership = membership_query(&model, &current, "project = DEV").unwrap();
        assert_eq!(membership.query.as_deref(), Some(q.as_str()));
        current["isIssueLimitExceeded"] = json!(true);
        assert!(membership_query(&model, &current, "project = DEV").is_err());
        current
            .as_object_mut()
            .unwrap()
            .remove("isIssueLimitExceeded");
        assert!(membership_query(&model, &current, "project = DEV").is_err());
        let mut bad = model.clone();
        bad["oldDoneIssuesCutoff"] = json!("-7d OR assignee IS EMPTY");
        assert!(membership_query(&bad, &plan, "project = DEV").is_err());
        let mut bad = plan.clone();
        bad["workViewIssueListKey"] = json!("another-board");
        assert!(membership_query(&model, &bad, "project = DEV").is_err());
        let mut missing = plan.clone();
        missing["boardIssueIds"] = json!([84, 9, 12]);
        let membership = membership_query(&model, &missing, "project = DEV").unwrap();
        assert_eq!(membership.missing, [12]);
        assert_eq!(membership.query.as_deref(), Some(q.as_str()));
        // Missing records do not relax validation of records that ARE present.
        for invalid in [json!(null), json!("false")] {
            missing["issues"][1]["done"] = invalid;
            assert!(membership_query(&model, &missing, "project = DEV").is_err());
        }
    }
    #[test]
    fn missing_membership_probe_is_scoped_and_handles_deleted_ids_without_strict_jql_validation() {
        let parameters = missing_membership_parameters("project = DEV OR labels = test", &[12, 34]);
        assert_eq!(
            parameters,
            vec![
                (
                    "jql",
                    "(project = DEV OR labels = test) AND issue IN (12,34)".into()
                ),
                ("validateQuery", "false".into()),
                ("fields", "status".into()),
                ("startAt", "0".into()),
                ("maxResults", "1".into()),
            ]
        );
        assert!(confirm_unavailable_membership(&json!({"issues":[],"total":0})).is_ok());
        for page in [
            json!({"issues":[{"id":"12"}],"total":1}),
            json!({"issues":[{"id":"12"}],"total":0}),
            json!({"issues":[],"total":1}),
            json!({"issues":[],"isLast":false}),
            json!({"issues":[],"total":"0"}),
            json!({"total":0}),
            json!({"issues":null,"total":0}),
            json!({}),
        ] {
            assert!(confirm_unavailable_membership(&page).is_err());
        }
    }
    #[test]
    fn all_missing_records_still_require_verification_and_never_query_the_whole_board() {
        let model = json!({"isSimpleBoard":true,"backlogStrategy":"ISSUE_LIST","boardIssueList":{"key":"synthetic-list"}});
        let mut plan = json!({"isTruncated":false,"isIssueLimitExceeded":false,"workViewIssueListKey":"synthetic-list","boardIssueIds":[34,"12"],"issues":[]});
        let membership = membership_query(&model, &plan, "project = DEV").unwrap();
        assert_eq!(membership.missing, [12, 34]);
        assert!(membership.query.is_none());
        for invalid in [
            json!(0),
            json!("12 OR project = DEV"),
            json!(-1),
            json!(null),
        ] {
            plan["boardIssueIds"] = json!([invalid]);
            assert!(membership_query(&model, &plan, "project = DEV").is_err());
        }
    }
    #[test]
    fn duplicate_records_remain_invalid_even_with_missing_membership() {
        let model = json!({"isSimpleBoard":true,"backlogStrategy":"ISSUE_LIST","boardIssueList":{"key":"synthetic-list"}});
        let plan = json!({"isTruncated":false,"isIssueLimitExceeded":false,"workViewIssueListKey":"synthetic-list","boardIssueIds":[12,34],"issues":[{"id":12,"done":false},{"id":"12","done":false}]});
        assert!(membership_query(&model, &plan, "project = DEV").is_err());
    }
    #[test]
    fn actual_epic_membership_keeps_rank_and_is_not_inferred_from_type() {
        let mut tickets = crate::data::demo_tickets();
        tickets[0].fields["issuetype"] = json!({"name":"Epic","hierarchyLevel":1});
        tickets[1].fields["issuetype"] = json!({"name":"Epic","hierarchyLevel":1});
        let w = merge_membership(
            vec![tickets[0].clone()],
            vec![tickets[2].clone(), tickets[1].clone()],
        )
        .unwrap();
        assert_eq!(
            w.items.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            ["DEV-101", "DEV-103", "DEV-102"]
        );
        assert_eq!(w.view_count(crate::config::BOARD), 1);
        assert_eq!(w.view_count(crate::config::BACKLOG), 2);
        assert!(!w.board.as_ref().unwrap().contains("DEV-102"));
    }
    #[test]
    fn empty_board_is_valid_and_does_not_query_all_project_issues() {
        let model = json!({"isSimpleBoard":true,"backlogStrategy":"ISSUE_LIST","boardIssueList":{"key":"synthetic-list"}});
        let plan = json!({"isTruncated":false,"isIssueLimitExceeded":false,"workViewIssueListKey":"synthetic-list","boardIssueIds":[],"issues":[]});
        assert!(
            membership_query(&model, &plan, "project = DEV")
                .unwrap()
                .query
                .is_none()
        );
    }
    #[test]
    fn membership_is_stable_and_keeps_completed_board_rows() {
        let mut t = data::demo_tickets();
        t[0].key = "DEV-84".into();
        t[1].key = "DEV-9".into();
        t[1].fields["status"] = json!({"name":"Done","statusCategory":{"key":"done"}});
        t[2].key = "DEV-61".into();
        assert!(merge_membership(vec![t[0].clone(), t[2].clone()], vec![t[2].clone()]).is_err());
        let w = merge_membership(vec![t[0].clone(), t[1].clone()], vec![t[2].clone()]).unwrap();
        assert_eq!(
            w.items.iter().map(|t| t.key.as_str()).collect::<Vec<_>>(),
            ["DEV-84", "DEV-9", "DEV-61"]
        );
        assert!(w.board.as_ref().unwrap().contains("DEV-9"));
        assert!(!w.board.as_ref().unwrap().contains("DEV-61"));
    }
    #[test]
    fn moves_have_one_valid_key_and_correct_direction() {
        assert_eq!(
            move_request(17, "DEV-9", true, None).unwrap(),
            ("board/17/issue".into(), json!({"issues":["DEV-9"]}))
        );
        assert_eq!(
            move_request(17, "DEV-9", false, None).unwrap().0,
            "backlog/17/issue"
        );
        assert!(move_request(17, "DEV-1,DEV-2", true, None).is_err());
        assert!(move_request(0, "DEV-1", false, None).is_err());
    }
    #[test]
    fn board_moves_rank_after_the_actual_bottom_in_the_same_single_ticket_request() {
        let membership = BoardMembership {
            query: Some("(key != DEV-9) AND (issue IN (84,61)) ORDER BY Rank ASC".into()),
            missing: Vec::new(),
        };
        let parameters = board_bottom_parameters(&membership).unwrap();
        assert_eq!(
            parameters,
            vec![
                (
                    "jql",
                    "(key != DEV-9) AND (issue IN (84,61)) ORDER BY Rank DESC".into()
                ),
                ("fields", "key".into()),
                ("startAt", "0".into()),
                ("maxResults", "1".into()),
            ]
        );
        let page = json!({"issues":[{"key":"DEV-61"}],"total":2});
        let after = board_bottom_key(&page, "DEV-9").unwrap();
        assert_eq!(
            move_request(17, "DEV-9", true, after.as_deref()).unwrap(),
            (
                "board/17/issue".into(),
                json!({"issues":["DEV-9"],"rankAfterIssue":"DEV-61"})
            )
        );
        assert!(move_request(17, "DEV-9", true, Some("DEV-9")).is_err());
        assert!(move_request(17, "DEV-9", true, Some("DEV-1,DEV-2")).is_err());
        assert!(move_request(17, "DEV-9", false, Some("DEV-61")).is_err());
        assert_eq!(
            move_request(17, "DEV-9", false, None).unwrap().1,
            json!({"issues":["DEV-9"]})
        );
    }
    #[test]
    fn empty_board_needs_no_anchor_and_invalid_bottom_responses_fail_closed() {
        let empty = BoardMembership {
            query: None,
            missing: Vec::new(),
        };
        assert!(board_bottom_parameters(&empty).is_none());
        assert_eq!(
            board_bottom_key(&json!({"issues":[],"total":0}), "DEV-9").unwrap(),
            None
        );
        for page in [
            json!({"issues":[],"total":1}),
            json!({"issues":[{"key":"DEV-61"}],"total":0}),
            json!({"issues":[{"key":"DEV-61"}]}),
            json!({"issues":[{"key":"DEV-61"},{"key":"DEV-84"}],"total":2}),
            json!({"issues":[{}],"total":1}),
            json!({"issues":[{"key":"DEV-1,DEV-2"}],"total":1}),
            json!({"issues":[{"key":"DEV-9"}],"total":1}),
            json!({"total":0}),
        ] {
            assert!(board_bottom_key(&page, "DEV-9").is_err());
        }
    }
    #[test]
    fn local_token_uses_site_origin_even_when_cli_profile_is_global_oauth() {
        let p = Profile {
            site: "example.atlassian.net".into(),
            cloud_id: "test-cloud".into(),
            account_id: "alex".into(),
            email: "alex@example.com".into(),
            auth_type: "oauth_global".into(),
        };
        let credentials = std::sync::Arc::new(crate::environment::Credentials {
            site: p.site.clone(),
            email: p.email.clone(),
            token: "synthetic-token".into(),
        });
        let api = BoardApi {
            id: 17,
            profile: p,
            credentials: Some(credentials),
            client: Client::new(),
            slots: Semaphore::new(2),
        };
        assert!(!api.uses_oauth());
        let url = api.url("board/17/issue").unwrap();
        assert_eq!(url.host_str(), Some("example.atlassian.net"));
        assert_eq!(url.path(), "/rest/agile/1.0/board/17/issue");
    }
    #[test]
    fn image_urls_are_fixed_pinned_numeric_and_redirect_free() {
        let p = Profile {
            site: "synthetic.atlassian.net".into(),
            cloud_id: "synthetic-cloud".into(),
            account_id: "alex".into(),
            email: "alex@example.com".into(),
            auth_type: "oauth_global".into(),
        };
        let credentials = std::sync::Arc::new(crate::environment::Credentials {
            site: p.site.clone(),
            email: p.email.clone(),
            token: "synthetic-token".into(),
        });
        let mut api = ImageApi {
            profile: p,
            credentials: Some(credentials),
            client: Client::new(),
            slots: Semaphore::new(2),
        };
        let url = api.url("23").unwrap();
        let request = api.image_request("23").unwrap().build().unwrap();
        assert_eq!(request.headers()[reqwest::header::ACCEPT], "*/*");
        assert_eq!(url.host_str(), Some("synthetic.atlassian.net"));
        assert_eq!(url.path(), "/rest/api/3/attachment/content/23");
        assert_eq!(url.query(), Some("redirect=false"));
        assert!(api.url("https://example.invalid/").is_err());
        let status_url = api.project_statuses_url("DEV").unwrap();
        assert_eq!(status_url.host_str(), Some("synthetic.atlassian.net"));
        assert_eq!(status_url.path(), "/rest/api/3/project/DEV/statuses");
        assert!(status_url.query().is_none());
        for invalid in [
            "",
            "../field",
            "DEV?token=secret",
            "DEV/other",
            "https://other.invalid",
            "DEV\n",
        ] {
            assert!(api.project_statuses_url(invalid).is_err());
        }
        api.credentials = None;
        let status_url = api.project_statuses_url("DEV").unwrap();
        assert_eq!(status_url.host_str(), Some("api.atlassian.com"));
        assert_eq!(
            status_url.path(),
            "/ex/jira/synthetic-cloud/rest/api/3/project/DEV/statuses"
        );
        let url = api.url("23").unwrap();
        assert_eq!(url.host_str(), Some("api.atlassian.com"));
        assert!(
            url.path()
                .starts_with("/ex/jira/synthetic-cloud/rest/api/3/")
        );
    }
    #[test]
    fn global_oauth_uses_its_own_keyring_entry_and_bearer_transport() {
        let mut p = Profile {
            site: "synthetic.atlassian.net".into(),
            cloud_id: "synthetic-cloud".into(),
            account_id: "synthetic-account".into(),
            email: "alex@example.com".into(),
            auth_type: "oauth_global".into(),
        };
        assert!(p.is_oauth());
        assert_eq!(
            p.keyring_username(),
            "oauth:synthetic-cloud:synthetic-account"
        );
        p.auth_type = "oauth".into();
        assert!(p.is_oauth());
        assert_eq!(
            p.keyring_username(),
            "jira:synthetic-cloud:synthetic-account"
        );
        p.auth_type = "api_token".into();
        assert!(!p.is_oauth());
        assert_eq!(
            p.keyring_username(),
            "jira:synthetic-cloud:synthetic-account"
        );
    }
    #[test]
    fn auth_envelopes_never_need_oauth_refresh_implementation() {
        assert_eq!(
            decode_credential(
                br#"{"access_token":"synthetic-only","refresh_token":"unused"}"#,
                true
            )
            .unwrap(),
            "synthetic-only"
        );
        assert!(decode_credential(b"not-json", true).is_err());
        assert_eq!(
            decode_credential(b"synthetic-token\n", false).unwrap(),
            "synthetic-token"
        );
    }
}
