//! Checks the answers of both servers in diff-params against the OpenAPI document, independently
//! of its allowlist.

use std::collections::HashMap;

use super::diff_params::cases::Case;
use crate::harness::{Json, Response, Validator};
use crate::json;

/// The first problem of a response, without payloads or credentials.
fn issue(response: &Response, operation: &Json, document: &Json) -> Option<String> {
    if response.status == 0 {
        return Some("transport".into());
    }
    let responses = &operation["responses"];
    let Some(declared) = responses.get(&response.status.to_string()).or(responses.get("default")) else {
        return Some(format!("undocumented status {}", response.status));
    };
    if response.status == 204 && !response.body.is_empty() {
        return Some("body on 204".into());
    }
    let content = declared.get("content").filter(|content| content.truthy())?;
    let mime = response.headers.media_type();
    let types: HashMap<_, _> = content
        .obj()
        .iter()
        .map(|(name, media)| (name.split(';').next().unwrap_or("").to_lowercase(), media))
        .collect();
    let family = format!("{}/*", mime.split('/').next().unwrap_or(""));
    let Some(media) = [mime.as_str(), &family, "*/*"].iter().find_map(|name| types.get(*name)) else {
        return Some(format!("unexpected content type {}", if mime.is_empty() { "(none)" } else { &mime }));
    };
    let schema = media.get("schema")?;
    if schema.get("format").is_some_and(|format| *format == "binary") {
        return None;
    }
    let value = if mime == "application/json" || mime.ends_with("+json") {
        let Ok(value) = Json::parse(&response.body) else { return Some("invalid JSON".into()) };
        value
    } else if mime.starts_with("text/") {
        let Ok(text) = std::str::from_utf8(&response.body) else { return Some("invalid text".into()) };
        text.into()
    } else {
        return None;
    };
    let problem = Validator::new(document).first(&value, schema)?;
    Some(format!("{} failed {}", problem.path, problem.keyword))
}

/// Audits each case with the answers of Jellyfin and of Jelly, in this order.
pub fn audit<'a>(rows: impl Iterator<Item = (&'a Case, [&'a Response; 2])>, document: &Json) -> Json {
    let paths = document["paths"].obj();
    let operations: HashMap<_, _> = paths
        .values()
        .flat_map(|path| path.obj().values())
        .filter_map(|operation| Some((operation.get("operationId")?.str(), operation)))
        .collect();
    let (mut conforming, mut shared, mut jelly_only) = (0, 0, 0);
    let (mut upstream_conforming, mut upstream_5xx, mut upstream_other) = (0, 0, 0);
    let mut findings = Vec::new();
    for (case, responses) in rows {
        let declared = paths.get(&case.route).and_then(|path| path.get(&case.method.to_lowercase()));
        let operation = declared.unwrap_or_else(|| operations[case.operation.as_str()]);
        let [upstream, jelly] = responses.map(|response| issue(response, operation, document));
        let [upstream_status, jelly_status] = responses.map(|response| response.status);
        if jelly.is_none() {
            conforming += 1;
        } else if jelly == upstream && jelly_status == upstream_status {
            shared += 1;
        } else {
            jelly_only += 1;
            match upstream_status {
                _ if upstream.is_none() => upstream_conforming += 1,
                500..600 => upstream_5xx += 1,
                _ => upstream_other += 1,
            }
        }
        if jelly.is_some() || upstream.is_some() {
            findings.push(json!({"case": case.id, "jelly": jelly, "upstream": upstream,
                "jelly_status": jelly_status, "upstream_status": upstream_status}));
        }
    }
    json!({
        "counts": {"conforming": conforming, "shared": shared, "jelly_only": jelly_only},
        "jelly_only_by_reference": {"upstream_conforming": upstream_conforming, "upstream_5xx": upstream_5xx,
            "upstream_other": upstream_other},
        "findings": findings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::Headers;

    const JSON: &str = "application/json; charset=utf-8";

    fn reply(status: u16, body: &[u8], mime: &str) -> Response {
        Response { status, headers: Headers(vec![("content-type".into(), mime.into())]), body: body.into() }
    }

    fn status(status: u16) -> Response {
        reply(status, br#"{"n":1}"#, JSON)
    }

    /// Audits pairs of answers, Jelly's first.
    fn compare(pairs: &[(Response, Response)]) -> Json {
        let schema = json!({"type": "object", "required": ["n"], "properties": {"n": {"type": "integer"}}});
        let operation = json!({"operationId": "Example", "responses": {
            "200": {"content": {"application/json": {"schema": {"$ref": "#/components/schemas/Example"}},
                                "audio/*": {"schema": {"type": "string", "format": "binary"}}}},
            "204": {}}});
        let document =
            json!({"paths": {"/example": {"get": operation}}, "components": {"schemas": {"Example": schema}}});
        let case = Case {
            id: "example".into(),
            method: "GET",
            route: "/example".into(),
            operation: "Example".into(),
            family: "baseline",
            note: String::new(),
            query: Vec::new(),
            body: None,
        };
        audit(pairs.iter().map(|(jelly, upstream)| (&case, [upstream, jelly])), &document)
    }

    #[test]
    fn the_contract_is_independent_of_the_reference() {
        let result = compare(&[
            (status(200), status(500)),
            (status(400), status(400)),
            (status(404), status(500)),
            (status(404), status(200)),
            (status(404), status(401)),
        ]);
        assert_eq!(result["counts"], json!({"conforming": 1, "shared": 1, "jelly_only": 3}));
        assert_eq!(
            result["jelly_only_by_reference"],
            json!({"upstream_5xx": 1, "upstream_conforming": 1, "upstream_other": 1})
        );
        assert_eq!(result["findings"][2]["upstream_status"], 500);
    }

    #[test]
    fn payload_problems_do_not_quote_the_payload() {
        let result = compare(
            &[
                reply(200, br#"{"n":"secret"}"#, JSON),
                reply(200, b"null", JSON),
                reply(200, b"{", JSON),
                reply(204, b"x", JSON),
                reply(200, br#"{"n":1}"#, "video/mp4"),
                status(0),
            ]
            .map(|jelly| (jelly, status(200))),
        );
        assert!(!result.to_string().contains("secret"));
        assert_eq!(
            result["findings"].col("jelly"),
            [
                "$.n failed type",
                "$ failed type",
                "invalid JSON",
                "body on 204",
                "unexpected content type video/mp4",
                "transport"
            ]
            .map(Json::from)
        );
    }

    #[test]
    fn binary_and_empty_answers_conform() {
        let result = compare(&[(reply(204, b"", JSON), status(200)), (reply(200, b"\xff", "audio/mp4"), status(200))]);
        assert_eq!(result["counts"], json!({"conforming": 2, "shared": 0, "jelly_only": 0}));
    }
}
