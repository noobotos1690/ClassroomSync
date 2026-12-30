//! Classroom v1 / Drive v3 over plain REST (ureq, rustls), only the fields we use.

use crate::auth::Session;
use crate::{Error, Result, Stop};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::fmt;
use std::io::{Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

/// A Google API error answer: (status, machine reason, human message).
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub reason: String,
    pub message: String,
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {} {}: {}", self.status, self.reason, self.message)
    }
}

impl ApiError {
    /// `http_error_info`: Google's `error.message` and the first `errors[]`/`details[]` reason.
    pub fn from_body(status: u16, body: &str) -> Self {
        let mut e = ApiError { status, reason: String::new(), message: body.trim().to_string() };
        if let Ok(v) = serde_json::from_str::<Value>(body) {
            let err = &v["error"];
            if let Some(m) = err["message"].as_str() {
                e.message = m.to_string();
            }
            for list in [&err["errors"], &err["details"]] {
                for d in list.as_array().into_iter().flatten() {
                    if e.reason.is_empty() {
                        e.reason = d["reason"].as_str().unwrap_or("").to_string();
                    }
                }
            }
        }
        if e.message.is_empty() {
            e.message = format!("HTTP {status}");
        }
        e
    }

    pub fn is_policy_block(&self) -> bool {
        let low = format!("{} {}", self.reason, self.message).to_lowercase();
        ["domain", "policy", "notauthorized", "disabled drive apps"].iter().any(|k| low.contains(k))
    }

    /// `explain_drive_error`: a plain-English, actionable message.
    pub fn explain_drive(&self) -> String {
        let low = format!("{} {}", self.reason, self.message).to_lowercase();
        if ["accessnotconfigured", "service_disabled", "has not been used", "is disabled"].iter().any(|k| low.contains(k)) {
            const CONSOLE: &str = "https://console.developers.google.com/";
            let link = self.message.find(CONSOLE).map(|i| {
                let rest = &self.message[i..];
                rest[..rest.find(char::is_whitespace).unwrap_or(rest.len())].trim_end_matches('.').to_string()
            });
            return format!(
                "The Google Drive API is not enabled in your Google Cloud project.\n\n\
                 Cloud Console → APIs & Services → Library → “Google Drive API” → Enable, \
                 wait 1–2 minutes, then Sync again.{}",
                link.map(|l| format!("\n\nDirect link:\n{l}")).unwrap_or_default()
            );
        }
        if low.contains("insufficient") || low.contains("scope") {
            return "The Google Drive permission wasn't granted.\n\n\
                    Click “Sign out”, sign in again and tick ALL checkboxes on Google's page."
                .into();
        }
        if self.is_policy_block() {
            return format!(
                "Your university's Google admin blocks Drive access for third-party apps.\n\nGoogle said: {}",
                self.message
            );
        }
        format!(
            "Google Drive refused access ({}, {}):\n{}",
            self.status,
            if self.reason.is_empty() { "no reason" } else { &self.reason },
            self.message
        )
    }
}

/// Where the APIs live (tests point these at a local fake server).
#[derive(Clone, Debug)]
pub struct Endpoints {
    pub classroom: String,
    pub drive: String,
    pub userinfo: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Endpoints {
            classroom: "https://classroom.googleapis.com/v1/".into(),
            drive: "https://www.googleapis.com/drive/v3/".into(),
            userinfo: "https://openidconnect.googleapis.com/v1/userinfo".into(),
        }
    }
}

/// One request, from connecting to the last byte. File downloads: until the answer starts, then
/// the longest gap without data.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Shared HTTP agent: status codes are answers, not errors.
pub fn agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_global(Some(REQUEST_TIMEOUT))
        .user_agent("ClassroomSync")
        .build()
        .into()
}

pub fn net(e: ureq::Error) -> Error {
    Error::Net(match e {
        ureq::Error::Timeout(_) => format!("Google didn't answer in time ({e})"),
        ureq::Error::Io(_) | ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => {
            format!("No internet, or Google can't be reached ({e})")
        }
        e => e.to_string(),
    })
}

/// Runs a blocking HTTP call on its own thread, so Stop works at once. A stopped call is left
/// behind; it ends by its own timeout.
pub(crate) fn off_thread<T: Send + 'static>(stop: &Stop, f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    stop.check()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(f()));
    loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => return r,
            Err(RecvTimeoutError::Timeout) => stop.check()?,
            Err(RecvTimeoutError::Disconnected) => return Err(Error::Net("the request crashed".into())),
        }
    }
}

/// Runs f again, once, 2 seconds after a network error.
pub(crate) fn retry<T>(stop: &Stop, f: impl Fn() -> Result<T>) -> Result<T> {
    match f() {
        Err(Error::Net(m)) => {
            crate::trace(&format!("{m}; trying once more"));
            stop.sleep(2.0)?;
            f()
        }
        r => r,
    }
}

/// Signed-in access to Classroom and Drive.
pub struct Google {
    pub session: Session,
    pub ep: Endpoints,
    agent: ureq::Agent,
}

type Response = ureq::http::Response<ureq::Body>;

impl Google {
    pub fn new(session: Session) -> Self {
        Self::with_endpoints(session, Endpoints::default())
    }

    pub fn with_endpoints(session: Session, ep: Endpoints) -> Self {
        let agent = session.agent().clone();
        Google { session, ep, agent }
    }

    /// GET with the bearer token → (status, what `read` made of the answer); again after a 401
    /// with a fresh token. `file`: a download, so no limit on the whole transfer.
    fn get<T: Send + 'static>(&self, url: &str, query: &[(&str, &str)], file: bool, read: fn(Response) -> Result<T>) -> Result<(u16, T)> {
        let stop = &self.session.stop;
        for attempt in 0..2 {
            let token = self.session.bearer(attempt > 0)?;
            let mut req = self.agent.get(url).header("Authorization", &format!("Bearer {token}"));
            for (k, v) in query {
                req = req.query(*k, *v);
            }
            if file {
                req = req.config().timeout_global(None).timeout_recv_response(Some(REQUEST_TIMEOUT)).build();
            }
            let (path, start) = (url.split('?').next().unwrap_or_default(), Instant::now());
            crate::trace(&format!("GET {path}"));
            let r = off_thread(stop, move || {
                let resp = req.call().map_err(net)?;
                Ok((resp.status().as_u16(), read(resp)?))
            });
            let ms = start.elapsed().as_millis();
            match &r {
                Ok((status, _)) => crate::trace(&format!("GET {path} -> HTTP {status}, {ms} ms")),
                Err(e) => crate::trace(&format!("GET {path} -> {}: {e}, {ms} ms", e.kind())),
            }
            if matches!(r, Ok((401, _))) && attempt == 0 {
                continue;
            }
            return r;
        }
        unreachable!()
    }

    /// GET → JSON, Google errors as `Error::Api`; one retry after a network error.
    pub fn get_json<T: DeserializeOwned>(&self, url: &str, query: &[(&str, &str)]) -> Result<T> {
        let (status, body) = retry(&self.session.stop, || {
            self.get(url, query, false, |mut r| r.body_mut().with_config().limit(1 << 28).read_to_vec().map_err(net))
        })?;
        if status >= 400 {
            return Err(Error::Api(ApiError::from_body(status, &String::from_utf8_lossy(&body))));
        }
        serde_json::from_slice(&body).map_err(|e| Error::Net(format!("bad answer from Google: {e}")))
    }

    /// Every page of a list call (pageSize=100), items under `key`.
    pub fn list_all<T: DeserializeOwned>(&self, url: &str, key: &str, query: &[(&str, &str)]) -> Result<Vec<T>> {
        let mut out = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut q = query.to_vec();
            q.push(("pageSize", "100"));
            if let Some(t) = &token {
                q.push(("pageToken", t));
            }
            let mut page: serde_json::Map<String, Value> = self.get_json(url, &q)?;
            if let Some(items) = page.remove(key) {
                out.extend(serde_json::from_value::<Vec<T>>(items).map_err(|e| Error::Net(format!("bad answer from Google: {e}")))?);
            }
            token = page.get("nextPageToken").and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from);
            if token.is_none() {
                return Ok(out);
            }
        }
    }

    pub fn classroom(&self, path: &str) -> String {
        format!("{}{}", self.ep.classroom, path)
    }

    pub fn drive(&self, path: &str) -> String {
        format!("{}{}", self.ep.drive, path)
    }

    /// Stream a GET into `w` with a fixed buffer, checking Stop between chunks.
    /// Transient failures (no answer, 429, 5xx) are retried 3 times from the start.
    pub fn download(&self, url: &str, query: &[(&str, &str)], w: &mut std::fs::File, stop: &Stop) -> Result<()> {
        let mut last = None;
        for wait in [0.0, 1.0, 2.0, 4.0] {
            stop.sleep(wait)?;
            w.set_len(0)?;
            std::io::Seek::rewind(w)?;
            match self.download_once(url, query, w, stop) {
                Err(Error::Net(m)) => last = Some(Error::Net(m)),
                Err(Error::Api(e)) if e.status == 429 || e.status >= 500 => last = Some(Error::Api(e)),
                r => return r,
            }
        }
        Err(last.expect("tried"))
    }

    fn download_once(&self, url: &str, query: &[(&str, &str)], w: &mut std::fs::File, stop: &Stop) -> Result<()> {
        let (status, mut resp) = self.get(url, query, true, Ok)?;
        if status >= 400 {
            let body = off_thread(stop, move || Ok(resp.body_mut().with_config().limit(1 << 20).read_to_string().unwrap_or_default()))?;
            return Err(Error::Api(ApiError::from_body(status, &body)));
        }
        // read on a thread of its own: a stalled connection must not hide Stop
        let mut body = resp.into_body().into_with_config().limit(u64::MAX).reader();
        let (tx, rx) = mpsc::sync_channel(4);
        std::thread::spawn(move || {
            loop {
                let mut buf = vec![0u8; 64 * 1024];
                let r = body.read(&mut buf).map(|n| {
                    buf.truncate(n);
                    buf
                });
                let last = !matches!(&r, Ok(b) if !b.is_empty());
                if tx.send(r).is_err() || last {
                    return;
                }
            }
        });
        let mut heard = Instant::now();
        loop {
            stop.check()?;
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Ok(b)) if b.is_empty() => return Ok(()),
                Ok(Ok(b)) => {
                    w.write_all(&b)?;
                    heard = Instant::now();
                }
                Ok(Err(e)) => return Err(Error::Net(format!("the connection broke ({e})"))),
                Err(RecvTimeoutError::Timeout) if heard.elapsed() < REQUEST_TIMEOUT => {}
                Err(_) => return Err(Error::Net("the download stalled".into())),
            }
        }
    }
}

// ── Classroom / Drive shapes (only the fields we use) ─────────────────────

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Course {
    pub id: String,
    pub name: String,
    pub section: Option<String>,
    pub course_state: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Item {
    pub id: String,
    pub title: Option<String>,
    pub text: Option<String>,
    pub description: Option<String>,
    pub creation_time: Option<String>,
    pub update_time: Option<String>,
    pub alternate_link: Option<String>,
    pub due_date: Option<DueDate>,
    pub due_time: Option<DueTime>,
    pub max_points: Option<serde_json::Number>,
    pub materials: Vec<Attachment>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct DueDate {
    pub year: i32,
    pub month: u32,
    pub day: u32,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct DueTime {
    pub hours: u32,
    pub minutes: u32,
}

/// A post's material or a submission's attachment.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Attachment {
    pub drive_file: Option<DriveFile>,
    pub youtube_video: Option<Video>,
    #[serde(rename = "youTubeVideo")]
    pub you_tube_video: Option<Video>,
    pub link: Option<Link>,
    pub form: Option<Form>,
}

/// Materials wrap the file twice (`driveFile.driveFile`); submission attachments don't.
#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct DriveFile {
    pub id: String,
    pub title: Option<String>,
    pub alternate_link: Option<String>,
    drive_file: Option<Box<DriveFile>>,
}

impl DriveFile {
    pub fn new(id: &str, title: Option<&str>, link: Option<&str>) -> Self {
        DriveFile { id: id.into(), title: title.map(Into::into), alternate_link: link.map(Into::into), drive_file: None }
    }
    /// The file itself, for both shapes.
    pub fn file(&self) -> &DriveFile {
        self.drive_file.as_deref().unwrap_or(self)
    }
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Video {
    pub title: Option<String>,
    pub alternate_link: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Link {
    pub url: Option<String>,
    pub title: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Form {
    pub form_url: Option<String>,
    pub title: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Submission {
    pub course_work_id: String,
    pub state: String,
    pub update_time: Option<String>,
    pub late: bool,
    pub assigned_grade: Option<f64>,
    pub alternate_link: Option<String>,
    pub short_answer_submission: Option<Answer>,
    pub multiple_choice_submission: Option<Answer>,
    pub assignment_submission: Option<AssignmentSubmission>,
    pub submission_history: Vec<History>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct Answer {
    pub answer: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(default)]
pub struct AssignmentSubmission {
    pub attachments: Vec<Attachment>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct History {
    pub state_history: Option<StateHistory>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct StateHistory {
    pub state: String,
    pub state_timestamp: Option<String>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct FileMeta {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    pub modified_time: String,
    pub shortcut_details: Option<Shortcut>,
}

#[derive(Deserialize, Default, Clone, Debug)]
#[serde(rename_all = "camelCase", default)]
pub struct Shortcut {
    pub target_id: Option<String>,
}

// fields= masks: keep answers small
pub const COURSE_FIELDS: &str = "nextPageToken,courses(id,name,section,courseState)";
pub const MATERIAL_FIELDS: &str =
    "nextPageToken,courseWorkMaterial(id,title,description,creationTime,updateTime,alternateLink,materials)";
pub const WORK_FIELDS: &str = "nextPageToken,courseWork(id,title,description,creationTime,updateTime,alternateLink,\
                               materials,dueDate,dueTime,maxPoints)";
pub const ANNOUNCEMENT_FIELDS: &str =
    "nextPageToken,announcements(id,text,creationTime,updateTime,alternateLink,materials)";
pub const SUBMISSION_FIELDS: &str = "nextPageToken,studentSubmissions(courseWorkId,state,updateTime,late,\
                                     assignedGrade,alternateLink,shortAnswerSubmission,multipleChoiceSubmission,\
                                     assignmentSubmission,submissionHistory)";
pub const FILE_FIELDS: &str = "id,name,mimeType,modifiedTime,shortcutDetails";

/// Courses I'm a student in, ACTIVE (+ ARCHIVED), sorted by lower-cased name.
pub fn list_courses(g: &Google, include_archived: bool) -> Result<Vec<Course>> {
    let mut q = vec![("studentId", "me"), ("courseStates", "ACTIVE"), ("fields", COURSE_FIELDS)];
    if include_archived {
        q.push(("courseStates", "ARCHIVED"));
    }
    let mut courses: Vec<Course> = g.list_all(&g.classroom("courses"), "courses", &q).map_err(|e| match e {
        Error::Api(e) if e.status == 403 && (e.is_policy_block() || crate::auth::is_blocked(&e.message)) => {
            Error::Setup(format!("{}\n\nGoogle said: {}", crate::auth::BLOCKED, e.message))
        }
        e => e,
    })?;
    courses.sort_by_key(|c| c.name.to_lowercase());
    Ok(courses)
}

/// The account e-mail: OpenID userinfo (works when Drive is blocked), then Drive `about`, else "".
pub fn account_email(g: &Google) -> String {
    if let Ok(v) = g.get_json::<Value>(&g.ep.userinfo, &[])
        && let Some(e) = v["email"].as_str().filter(|e| !e.is_empty()) {
            return e.to_string();
        }
    g.get_json::<Value>(&g.drive("about"), &[("fields", "user(emailAddress)")])
        .ok()
        .and_then(|v| v["user"]["emailAddress"].as_str().map(String::from))
        .unwrap_or_default()
}

/// Fail fast with a clear message instead of N identical per-file errors.
pub fn drive_precheck(g: &Google) -> Result<()> {
    match g.get_json::<Value>(&g.drive("about"), &[("fields", "user(emailAddress)")]) {
        Ok(_) => Ok(()),
        Err(Error::Api(e)) if e.is_policy_block() => Err(Error::DriveBlocked(e.explain_drive())),
        Err(Error::Api(e)) => Err(Error::Setup(e.explain_drive())),
        Err(e) => Err(e),
    }
}
