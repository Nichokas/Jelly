//! Validates JSON against the OpenAPI 3.0 schemas in the pinned Jellyfin specification.
//! It covers the keywords that specification uses and panics on a schema keyword it does not know.

use super::Json;

/// One violation: a JSONPath into the value and the schema keyword that failed.
#[derive(Debug, PartialEq)]
pub struct Problem {
    pub path: String,
    pub keyword: &'static str,
}

pub struct Validator<'a> {
    document: &'a Json,
}

impl<'a> Validator<'a> {
    pub fn new(document: &'a Json) -> Self {
        Validator { document }
    }

    /// Problems in the order the schema declares its keywords.
    pub fn problems(&self, value: &Json, schema: &Json) -> Vec<Problem> {
        let mut found = Vec::new();
        self.walk(value, schema, "$", &mut found);
        found
    }

    pub fn first(&self, value: &Json, schema: &Json) -> Option<Problem> {
        self.problems(value, schema).into_iter().next()
    }

    fn resolve(&self, reference: &str) -> &'a Json {
        let path = reference.strip_prefix("#/").unwrap_or_else(|| panic!("external $ref {reference}"));
        path.split('/').fold(self.document, |node, part| &node[&part.replace("~1", "/").replace("~0", "~")])
    }

    fn walk(&self, value: &Json, schema: &Json, path: &str, found: &mut Vec<Problem>) {
        if let Some(reference) = schema.get("$ref") {
            return self.walk(value, self.resolve(reference.str()), path, found);
        }
        for (keyword, rule) in schema.obj() {
            let mut fail = |keyword| found.push(Problem { path: path.into(), keyword });
            match keyword.as_str() {
                "type" => {
                    let nullable = schema.get("nullable").is_some_and(|flag| *flag == true);
                    if !(value.is_null() && nullable) && !is_type(value, rule.str()) {
                        fail("type");
                    }
                }
                "enum" => {
                    if !rule.iter().any(|allowed| allowed == value) {
                        fail("enum");
                    }
                }
                "minLength" => {
                    if matches!(value, Json::Str(text) if (text.chars().count() as i64) < rule.int()) {
                        fail("minLength");
                    }
                }
                "maxLength" => {
                    if matches!(value, Json::Str(text) if (text.chars().count() as i64) > rule.int()) {
                        fail("maxLength");
                    }
                }
                "minimum" => {
                    if matches!(value, Json::Num(_)) && value.float() < rule.float() {
                        fail("minimum");
                    }
                }
                "maximum" => {
                    if matches!(value, Json::Num(_)) && value.float() > rule.float() {
                        fail("maximum");
                    }
                }
                "pattern" => {
                    if let Json::Str(text) = value {
                        let pattern =
                            fancy_regex::Regex::new(rule.str()).expect("the specification's patterns compile");
                        if !pattern.is_match(text).unwrap_or(false) {
                            fail("pattern");
                        }
                    }
                }
                "required" => {
                    if let Json::Obj(map) = value {
                        for name in rule {
                            let property = schema.get("properties").and_then(|all| all.get(name.str()));
                            let flagged = |flag| property.and_then(|p| p.get(flag)).is_some_and(Json::truthy);
                            if !map.contains_key(name.str()) && !flagged("readOnly") && !flagged("writeOnly") {
                                fail("required");
                            }
                        }
                    }
                }
                "properties" => {
                    if let Json::Obj(map) = value {
                        for (name, child) in rule.obj() {
                            if let Some(field) = map.get(name) {
                                self.walk(field, child, &join(path, name), found);
                            }
                        }
                    }
                }
                "additionalProperties" => {
                    if let Json::Obj(map) = value {
                        let known = |name: &str| schema.get("properties").is_some_and(|all| all.has(name));
                        let mut extras = map.iter().filter(|(name, _)| !known(name)).peekable();
                        match rule {
                            Json::Bool(true) => {}
                            Json::Bool(false) => {
                                if extras.peek().is_some() {
                                    fail("additionalProperties");
                                }
                            }
                            child => extras.for_each(|(name, field)| self.walk(field, child, &join(path, name), found)),
                        }
                    }
                }
                "items" => {
                    if let Json::Arr(values) = value {
                        for (index, element) in values.iter().enumerate() {
                            self.walk(element, rule, &format!("{path}[{index}]"), found);
                        }
                    }
                }
                "allOf" => rule.iter().for_each(|child| self.walk(value, child, path, found)),
                "oneOf" | "anyOf" => {
                    assert!(!schema.has("discriminator"), "discriminators are not supported");
                    let matching = rule.iter().filter(|child| self.problems(value, child).is_empty()).count();
                    match keyword.as_str() {
                        "oneOf" if matching != 1 => fail("oneOf"),
                        "anyOf" if matching == 0 => fail("anyOf"),
                        _ => {}
                    }
                }
                "nullable" | "format" | "description" | "default" | "deprecated" | "readOnly" | "writeOnly"
                | "title" | "example" | "discriminator" => {}
                other if other.starts_with("x-") => {}
                other => panic!("unsupported schema keyword {other}"),
            }
        }
    }
}

fn join(path: &str, name: &str) -> String {
    let plain = !name.is_empty()
        && name.chars().all(|char| char.is_alphanumeric() || char == '_')
        && !name.starts_with(|char: char| char.is_ascii_digit());
    if plain { format!("{path}.{name}") } else { format!("{path}['{name}']") }
}

fn is_type(value: &Json, kind: &str) -> bool {
    match (kind, value) {
        ("integer", Json::Num(number)) => !number.is_f64() || value.float().fract() == 0.0,
        ("number", Json::Num(_)) | ("string", Json::Str(_)) | ("boolean", Json::Bool(_)) => true,
        ("array", Json::Arr(_)) | ("object", Json::Obj(_)) => true,
        ("integer" | "number" | "string" | "boolean" | "array" | "object", _) => false,
        _ => panic!("unsupported schema type {kind}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    #[test]
    fn reports_the_path_and_keyword_of_each_violation() {
        let document = json!({"components": {"schemas": {"Row": {
            "type": "object", "required": ["Id"], "additionalProperties": false,
            "properties": {"Id": {"type": "string", "minLength": 1}, "Next": {"$ref": "#/components/schemas/Row"},
                           "Size": {"type": "integer", "nullable": true}, "Kind": {"enum": ["A", "B"]}}}}}});
        let schema = json!({"type": "array", "items": {"$ref": "#/components/schemas/Row"}});
        let check = |value: Json| {
            let found = Validator::new(&document).problems(&value, &schema);
            found.into_iter().map(|p| format!("{} {}", p.path, p.keyword)).collect::<Vec<_>>()
        };
        assert!(check(json!([{"Id": "a", "Size": null, "Kind": "B"}, {"Id": "b", "Size": 2.0}])).is_empty());
        assert_eq!(check(json!([{"Id": ""}])), ["$[0].Id minLength"]);
        assert_eq!(check(json!([{"Id": null}])), ["$[0].Id type"]);
        assert_eq!(check(json!([{"Id": "a", "Next": {"Size": "x"}}])), ["$[0].Next.Size type", "$[0].Next required"]);
        assert_eq!(check(json!([{"Id": "a", "Kind": "C", "Other": 1}])).len(), 2);
        assert_eq!(check(json!({})), ["$ type"]);
    }
}
