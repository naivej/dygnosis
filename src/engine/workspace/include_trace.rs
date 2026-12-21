//! Evidence from actual include calls. Reads never run the resolver again.
use super::*;
use crate::engine::language::macro_expand::{FilenameValue, MacroFileEvent, directive_name};
use serde_json::{Value, json};

const CALL_LIMIT: usize = 1024;
const BYTE_LIMIT: usize = 1024 * 1024;
type Site = (String, Span);

#[derive(Default)]
pub(super) struct Trace {
    calls: Vec<Call>,
    paths: HashMap<PathBuf, Site>,
    bytes: usize,
    limited: bool,
    recording: bool,
    /// Small routing facts stay available even when verbose report evidence
    /// was dropped. Never treat a partial list of routes as unique.
    routes: HashMap<(String, u32), Vec<Route>>,
    route_bytes: usize,
    pub(super) routes_limited: bool,
}
struct Route {
    parent: usize,
    call: usize,
    target: Option<String>,
}
struct Call {
    site: Site,
    id: usize,
    parent: Option<usize>,
    filename: String,
    failure: Option<String>,
    context: String,
    values: Vec<FilenameValue>,
    attempts: Vec<Attempt>,
    target: Option<String>,
    acquired: bool,
    configured: usize,
    absolute: bool,
}
struct Attempt {
    path: String,
    origin: String,
    location: Option<Site>,
    selected: bool,
}

impl Trace {
    fn reserve(&mut self, n: usize) -> bool {
        if n > BYTE_LIMIT - self.bytes {
            self.limited = true;
            return false;
        }
        self.bytes += n;
        true
    }
    pub(super) fn path(&mut self, dir: &Path, file: &str, span: Span) {
        if !self.paths.contains_key(dir)
            && self.reserve(128 + file.len() + dir.as_os_str().len() * 2)
        {
            self.paths.insert(dir.to_owned(), (file.to_owned(), span));
        }
    }
    pub(super) fn route(&mut self, event: &MacroFileEvent<'_>, target: Option<&str>) {
        let size = 144 + event.file.len() + target.map_or(0, str::len);
        if self.routes_limited || size > BYTE_LIMIT - self.route_bytes {
            self.routes_limited = true;
            return;
        }
        self.route_bytes += size;
        self.routes
            .entry((event.file.to_owned(), event.span.start))
            .or_default()
            .push(Route {
                parent: event.parent_calls.last().copied().unwrap_or(0),
                call: event.call,
                target: target.map(str::to_owned),
            });
    }
    pub(super) fn begin(&mut self, event: &mut MacroFileEvent<'_>, name: &str, configured: usize) {
        self.recording = false;
        if self.calls.len() >= CALL_LIMIT {
            self.limited = true;
            return;
        }
        let size = 384
            + event.file.len()
            + event.context.len()
            + event.failure.as_ref().map_or(0, String::len)
            + name.len()
            + event
                .values
                .iter()
                .map(|v| {
                    192 + v.name.len() + v.value.len() + v.site.as_ref().map_or(0, |s| s.0.len())
                })
                .sum::<usize>();
        if !self.reserve(size) {
            return;
        }
        self.limited |= event.values_limited;
        self.recording = true;
        self.calls.push(Call {
            site: (event.file.to_owned(), event.span),
            id: event.call,
            parent: event.parent_calls.last().copied(),
            filename: name.to_owned(),
            failure: event.failure.take(),
            context: std::mem::take(&mut event.context),
            values: std::mem::take(&mut event.values),
            attempts: vec![],
            target: None,
            acquired: false,
            configured,
            absolute: overlay_absolute(name) || Path::new(name).is_absolute(),
        });
    }
    pub(super) fn attempt(&mut self, path: &Path, dirs: &[PathBuf], i: usize, selected: bool) {
        let dir = i
            .checked_sub(1)
            .and_then(|n| dirs.get(n))
            .map(PathBuf::as_path);
        if !self.recording {
            return;
        }
        let len = dir
            .and_then(|d| self.paths.get(d))
            .map_or(0, |site| site.0.len());
        if !self.reserve(256 + path.as_os_str().len() * 3 + len) {
            return;
        }
        let call = self.calls.last_mut().unwrap();
        let location = dir
            .filter(|_| i > call.configured)
            .and_then(|d| self.paths.get(d))
            .cloned();
        let origin = if call.absolute {
            "Absolute filename".to_owned()
        } else if i == 0 {
            "Model root folder".to_owned()
        } else if i <= call.configured {
            format!("Configured search path {i}")
        } else {
            "@#includepath".to_owned()
        };
        call.attempts.push(Attempt {
            path: path.to_string_lossy().into_owned(),
            origin,
            location,
            selected,
        });
    }
    pub(super) fn selected(&mut self, target: &str) {
        if self.recording && self.reserve(target.len()) {
            self.calls.last_mut().unwrap().target = Some(target.to_owned());
        }
    }
    pub(super) fn acquired(&mut self) {
        if self.recording {
            self.calls.last_mut().unwrap().acquired = true
        }
    }
    pub(super) fn children(
        &self,
        file: &str,
        span: Span,
        parents: &[usize],
    ) -> impl Iterator<Item = (usize, Option<&str>)> {
        self.routes
            .get(&(file.to_owned(), span.start))
            .into_iter()
            .flatten()
            .filter(move |r| parents.binary_search(&r.parent).is_ok())
            .map(|r| (r.call, r.target.as_deref()))
    }
    pub(super) fn targets(&self, file: &str, span: Span) -> impl Iterator<Item = Option<&str>> {
        self.routes
            .get(&(file.to_owned(), span.start))
            .into_iter()
            .flatten()
            .map(|r| r.target.as_deref())
    }
    fn call(&self, id: usize) -> Option<&Call> {
        self.calls
            .binary_search_by_key(&id, |c| c.id)
            .ok()
            .map(|i| &self.calls[i])
    }
    fn chain(
        &self,
        mut id: Option<usize>,
        location: &mut impl FnMut(&str, Span) -> Option<Value>,
    ) -> Option<Vec<Value>> {
        let mut result = vec![];
        while let Some(i) = id {
            let call = self.call(i)?;
            result.push(location(&call.site.0, call.site.1)?);
            id = call.parent;
        }
        result.reverse();
        Some(result)
    }
}

impl Workspace {
    pub(crate) fn include_chain(
        &self,
        root: &str,
        call: u64,
        mut location: impl FnMut(&str, Span) -> Option<Value>,
    ) -> Option<Vec<Value>> {
        if call == 0 {
            return None;
        }
        self.spliced
            .get(root)?
            .include_trace
            .chain(Some(call as usize), &mut location)
    }

    pub(crate) fn include_resolution(
        &self,
        root: &str,
        file: &str,
        byte: u32,
        end: u32,
        page: impl FnOnce(usize, bool) -> std::ops::Range<usize>,
        mut location: impl FnMut(&str, Span) -> Option<Value>,
    ) -> Result<Value, &'static str> {
        const PLACE: &str = "Place the cursor or a selection inside one @#include directive.";
        let key = self.document_key(root);
        let source = self
            .source_document_at(&key, file)
            .ok_or("The written file is unavailable for this model.")?;
        let written = source
            .macro_source()
            .ok_or("The macro scan was limited. Include resolution is unavailable.")?;
        let i = written.tokens.partition_point(|t| t.span.end <= byte);
        let token = written.tokens.get(i).ok_or(PLACE)?;
        let directive = token.text(&written.original).trim_end_matches(['\r', '\n']);
        let span = Span {
            start: token.span.start,
            end: token.span.start + directive.len() as u32,
        };
        if token.kind != crate::engine::language::lexer::TokenKind::MacroDir
            || !directive_name(directive).eq_ignore_ascii_case("include")
            || byte < span.start
            || byte >= span.end
            || end < byte
            || end > span.end
        {
            return Err(PLACE);
        }
        let model = self
            .spliced
            .get(&key)
            .ok_or("The model has no current macro execution.")?;
        let trace = &model.include_trace;
        let calls: Vec<_> = trace
            .calls
            .iter()
            .filter(|c| c.site.0 == file && c.site.1 == token.span)
            .collect();
        let mut limited = trace.limited;
        let mut complete = !limited
            && calls.iter().all(|c| {
                c.failure.is_none() && (c.acquired || c.target.is_none() && !c.attempts.is_empty())
            });
        let mut executions = vec![];
        let mut remaining = 2 * BYTE_LIMIT;
        for call in &calls[page(calls.len(), complete)] {
            if crate::engine::control::cancelled() {
                return Err("The include report was cancelled.");
            }
            let mut values = vec![];
            for v in &call.values {
                let mut item = json!({"name":v.name,"value":v.value,"origin":v.origin});
                if let Some((file, span)) = &v.site
                    && let Some(site) = location(file, *span)
                {
                    item["location"] = site
                }
                values.push(item);
            }
            let mut attempts = vec![];
            for a in &call.attempts {
                let mut item = json!({"path":a.path,"origin":a.origin,"result":if a.selected{"Selected"}else{"Not found"}});
                if let Some((file, span)) = &a.location
                    && let Some(site) = location(file, *span)
                {
                    item["location"] = site
                }
                attempts.push(item);
            }
            let chain = trace.chain(call.parent, &mut location).unwrap_or_else(|| {
                complete = false;
                vec![]
            });
            let mut row = json!({"call":call.id,"filename":call.filename,"values":values,"attempts":attempts,"include_chain":chain});
            if !call.context.is_empty() {
                row["context"] = json!(call.context)
            }
            if let Some(cause) = &call.failure {
                row["cause"] = json!(format!("{cause} No lookup ran."));
                complete = false;
            } else if let Some(target) = &call.target {
                if let Some(loc) = location(target, Span::new(0, 0)) {
                    row["target"] = loc
                }
                if !call.acquired {
                    row["cause"] = json!(
                        "The selected file could not be read or exceeded the macro work limit."
                    );
                    complete = false;
                }
            } else if call.attempts.iter().any(|a| a.selected) {
                row["cause"] = json!("The selected file's location exceeded the trace limit.");
            } else if call.attempts.is_empty() {
                row["cause"] = json!("No lookup details are available for this input.");
                complete = false;
            } else {
                row["cause"] = json!("The file was not found in the searched folders.");
            }
            let size = row.to_string().len();
            if size > remaining {
                limited = true;
                complete = false;
                break;
            }
            remaining -= size;
            executions.push(row);
        }
        let mut result = json!({"directive":directive,"location":location(file,span).ok_or(PLACE)?,"executions":executions});
        if limited {
            result["limited"] = json!(true);
            result["message"] = json!(
                "The include report reached a call, value or byte limit. Some executions or details were omitted."
            );
        } else if calls.is_empty() {
            let message = if source.availability(token.span) == SourceAvailability::Inactive {
                "This directive is inactive in the selected configuration. No lookup ran."
            } else if let Some((_, _, _, message)) = model
                .refusal
                .as_ref()
                .filter(|(path, s, _, _)| path == file && *s == token.span)
            {
                complete = false;
                message.as_str()
            } else if model.limit.is_some() {
                complete = false;
                "Macro execution reached a work limit before this lookup."
            } else if model
                .availability_index
                .matching(file, token.span)
                .any(|r| r.active)
            {
                complete = false;
                "The filename could not be evaluated reliably. No lookup ran."
            } else {
                complete = false;
                "Execution did not reach this directive or could not be verified. No lookup was recorded."
            };
            result["message"] = json!(message);
        } else if !complete {
            result["message"] =
                json!("Some include details are unavailable. Only recorded lookups are shown.")
        }
        result["complete"] = json!(complete);
        Ok(result)
    }
}
