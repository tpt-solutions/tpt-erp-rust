//! OpenAPI 3.0 document for a `TptApi` router, built from the fields `TptEntity` records.
//!
//! The generated router serves this document at `<path>/openapi.json`. Every operation is
//! marked as requiring a bearer token, because the router fails closed without a principal.

use serde_json::{Map, Value, json};

/// One entity field, as described to OpenAPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenApiField {
    /// The field name, as it appears in JSON.
    pub name: &'static str,
    /// JSON Schema `type`. `None` leaves the schema unconstrained, because the Rust type has no
    /// safe mapping. A wrong type would be worse than none.
    pub json_type: Option<&'static str>,
    /// JSON Schema `format`, when one applies (for example `date-time`).
    pub format: Option<&'static str>,
    /// Whether the field must be present on writes (`false` for `Option<T>`).
    pub required: bool,
    /// Whether the field is a list filter (every non-id, non-audit field is).
    pub filterable: bool,
}

fn field_schema(field: &OpenApiField) -> Value {
    let mut s = Map::new();
    if let Some(t) = field.json_type {
        s.insert("type".into(), json!(t));
    }
    if let Some(f) = field.format {
        s.insert("format".into(), json!(f));
    }
    Value::Object(s)
}

/// Query parameters a filterable field adds to the list endpoint. They mirror the filter
/// the generated `Filter` type applies: equality, plus substring and prefix for strings and
/// min and max for numbers and dates.
fn filter_params(field: &OpenApiField) -> Vec<Value> {
    let mut params = vec![json!({
        "name": field.name, "in": "query", "required": false, "schema": field_schema(field)
    })];
    let is_string = field.json_type == Some("string") && field.format.is_none();
    let is_range = matches!(field.json_type, Some("integer") | Some("number"))
        || field.format == Some("date-time");
    if is_string {
        for suffix in ["contains", "prefix"] {
            params.push(json!({
                "name": format!("{}_{suffix}", field.name), "in": "query", "required": false,
                "schema": { "type": "string" }
            }));
        }
    }
    if is_range {
        for suffix in ["min", "max"] {
            params.push(json!({
                "name": format!("{}_{suffix}", field.name), "in": "query", "required": false,
                "schema": field_schema(field)
            }));
        }
    }
    params
}

/// Build the OpenAPI 3.0 document for an entity's CRUD routes.
///
/// `base_path` is the collection path (for example `/products`). `schema_name` names the
/// entity under `components/schemas`.
pub fn document(title: &str, base_path: &str, schema_name: &str, fields: &[OpenApiField]) -> Value {
    let id_path = format!("{base_path}/{{id}}");
    let schema_ref = json!({ "$ref": format!("#/components/schemas/{schema_name}") });

    let properties: Map<String, Value> = fields
        .iter()
        .map(|f| (f.name.to_string(), field_schema(f)))
        .collect();
    let required: Vec<&str> = fields
        .iter()
        .filter(|f| f.required)
        .map(|f| f.name)
        .collect();
    let mut entity_schema = json!({ "type": "object", "properties": properties });
    if !required.is_empty() {
        entity_schema["required"] = json!(required);
    }

    let mut list_params = vec![
        json!({ "name": "page", "in": "query", "required": false,
                "schema": { "type": "integer", "minimum": 1 } }),
        json!({ "name": "per_page", "in": "query", "required": false,
                "schema": { "type": "integer", "minimum": 1 } }),
    ];
    for f in fields.iter().filter(|f| f.filterable) {
        list_params.extend(filter_params(f));
    }

    let id_param = json!({ "name": "id", "in": "path", "required": true,
                           "schema": { "type": "string" } });
    let body = |schema: &Value| {
        json!({ "required": true,
        "content": { "application/json": { "schema": schema } } })
    };
    let response = |description: &str| json!({ "description": description });
    let auth_errors = || {
        json!({
            "401": response("missing or invalid bearer token"),
            "403": response("the policy denied this operation"),
        })
    };
    let merge = |base: Value, extra: Value| {
        let mut out = base.as_object().cloned().unwrap_or_default();
        out.extend(extra.as_object().cloned().unwrap_or_default());
        Value::Object(out)
    };

    let collection_responses = merge(
        json!({ "200": response("a page of matching entities") }),
        auth_errors(),
    );
    let create_responses = merge(
        json!({
            "201": response("created"),
            "400": response("validation failed"),
            "409": response("an entity with this id already exists"),
        }),
        auth_errors(),
    );
    let item_read = merge(
        json!({
            "200": response("the entity"),
            "404": response("no entity with this id"),
        }),
        auth_errors(),
    );
    let item_write = merge(
        json!({
            "200": response("the replaced entity"),
            "400": response("validation failed, or the body id does not match the path"),
            "404": response("no entity with this id"),
        }),
        auth_errors(),
    );
    let item_delete = merge(
        json!({
            "204": response("deleted"),
            "404": response("no entity with this id"),
        }),
        auth_errors(),
    );

    json!({
        "openapi": "3.0.3",
        "info": { "title": title, "version": "1.0.0" },
        "security": [{ "bearerAuth": [] }],
        "paths": {
            base_path: {
                "get": {
                    "summary": format!("List {schema_name}"),
                    "operationId": format!("list{schema_name}"),
                    "parameters": list_params,
                    "responses": collection_responses,
                },
                "post": {
                    "summary": format!("Create {schema_name}"),
                    "operationId": format!("create{schema_name}"),
                    "requestBody": body(&schema_ref),
                    "responses": create_responses,
                },
            },
            id_path: {
                "get": {
                    "summary": format!("Fetch one {schema_name}"),
                    "operationId": format!("get{schema_name}"),
                    "parameters": [id_param.clone()],
                    "responses": item_read,
                },
                "put": {
                    "summary": format!("Replace one {schema_name}"),
                    "operationId": format!("replace{schema_name}"),
                    "parameters": [id_param.clone()],
                    "requestBody": body(&schema_ref),
                    "responses": item_write,
                },
                "delete": {
                    "summary": format!("Delete one {schema_name}"),
                    "operationId": format!("delete{schema_name}"),
                    "parameters": [id_param],
                    "responses": item_delete,
                },
            },
        },
        "components": {
            "schemas": { schema_name: entity_schema },
            "securitySchemes": {
                "bearerAuth": { "type": "http", "scheme": "bearer", "bearerFormat": "JWT" }
            },
        },
    })
}

/// Generate a TypeScript client for a document from [`document`]: an interface per schema and one
/// async function per operation. Every function takes the bearer token first and calls `fetch`,
/// so the client has no runtime dependency. The document describes one entity, and its schema
/// is the type used for request and response bodies.
pub fn typescript_client(doc: &Value) -> String {
    let mut out = String::from("// Generated from openapi.json. Do not edit by hand.\n\n");
    out.push_str("export type Page<T> = { items: T[]; total: number };\n\n");
    out.push_str(TS_REQUEST_HELPER);

    let schemas = doc["components"]["schemas"]
        .as_object()
        .cloned()
        .unwrap_or_default();
    for (name, schema) in &schemas {
        let required: Vec<&str> = schema["required"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        out.push_str(&format!("export interface {name} {{\n"));
        for (prop, prop_schema) in schema["properties"].as_object().into_iter().flatten() {
            let optional = if required.contains(&prop.as_str()) {
                ""
            } else {
                "?"
            };
            out.push_str(&format!("  {prop}{optional}: {};\n", ts_type(prop_schema)));
        }
        out.push_str("}\n\n");
    }
    let entity = schemas
        .keys()
        .next()
        .cloned()
        .unwrap_or_else(|| "unknown".into());

    for (path, item) in doc["paths"].as_object().into_iter().flatten() {
        for (method, op) in item.as_object().into_iter().flatten() {
            let Some(op_id) = op["operationId"].as_str() else {
                continue;
            };
            let has_id = path.contains("{id}");
            let lists = method == "get" && !has_id;
            let has_body = op.get("requestBody").is_some();
            let url = path.replace("{id}", "${encodeURIComponent(id)}");

            let mut params = vec!["token: string".to_string()];
            if has_id {
                params.push("id: string".into());
            }
            if has_body {
                params.push(format!("body: {entity}"));
            }
            if lists {
                params.push(
                    "query: Record<string, string | number | boolean | undefined> = {}".into(),
                );
            }
            let ret = match method.as_str() {
                "get" if lists => format!("Page<{entity}>"),
                "delete" => "void".to_string(),
                _ => entity.clone(),
            };
            let mut options = Vec::new();
            if has_body {
                options.push("body");
            }
            if lists {
                options.push("query");
            }
            let options = if options.is_empty() {
                String::new()
            } else {
                format!(", {{ {} }}", options.join(", "))
            };
            out.push_str(&format!(
                "export async function {op_id}({}): Promise<{ret}> {{\n  return request<{ret}>(\"{}\", `{url}`, token{options});\n}}\n\n",
                params.join(", "),
                method.to_uppercase(),
            ));
        }
    }
    out
}

fn ts_type(schema: &Value) -> &'static str {
    match schema["type"].as_str() {
        Some("string") => "string",
        Some("integer") | Some("number") => "number",
        Some("boolean") => "boolean",
        _ => "unknown",
    }
}

const TS_REQUEST_HELPER: &str = r#"async function request<T>(
  method: string,
  url: string,
  token: string,
  options: { query?: Record<string, string | number | boolean | undefined>; body?: unknown } = {},
): Promise<T> {
  const params = new URLSearchParams();
  for (const [key, value] of Object.entries(options.query ?? {})) {
    if (value !== undefined) params.append(key, String(value));
  }
  const qs = params.toString();
  const headers: Record<string, string> = { authorization: `Bearer ${token}` };
  if (options.body !== undefined) headers["content-type"] = "application/json";
  const res = await fetch(qs ? `${url}?${qs}` : url, {
    method,
    headers,
    body: options.body === undefined ? undefined : JSON.stringify(options.body),
  });
  if (!res.ok) throw new Error(`${method} ${url} failed with HTTP ${res.status}`);
  if (res.status === 204) return undefined as T;
  return (await res.json()) as T;
}

"#;

/// A small reference page served at `<path>/docs`. It fetches `openapi.json` next to it and
/// lists every operation. It has no external dependencies and builds the table with `textContent`,
/// so nothing from the document is ever parsed as HTML.
pub const DOCS_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>API reference</title>
<style>
body { font-family: system-ui, sans-serif; margin: 16px; max-width: 960px; }
table { border-collapse: collapse; width: 100%; }
th, td { border-bottom: 1px solid #ccc; padding: 6px 8px; text-align: left; vertical-align: top; }
code { font-family: ui-monospace, monospace; }
</style>
</head>
<body>
<h1 id="title">API reference</h1>
<table>
<thead><tr><th>Method</th><th>Path</th><th>Summary</th></tr></thead>
<tbody id="operations"></tbody>
</table>
<script>
fetch("openapi.json")
  .then(function (r) { return r.json(); })
  .then(function (doc) {
    document.getElementById("title").textContent = doc.info.title;
    var body = document.getElementById("operations");
    Object.keys(doc.paths).forEach(function (path) {
      var item = doc.paths[path];
      Object.keys(item).forEach(function (method) {
        var tr = document.createElement("tr");
        [method.toUpperCase(), path, item[method].summary || ""].forEach(function (text) {
          var td = document.createElement("td");
          var code = document.createElement("code");
          code.textContent = text;
          td.appendChild(code);
          tr.appendChild(td);
        });
        body.appendChild(tr);
      });
    });
  })
  .catch(function () {
    document.getElementById("title").textContent = "Could not load openapi.json";
  });
</script>
</body>
</html>
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typescript_client_has_interface_and_typed_functions() {
        let doc = document("Products", "/products", "Product", &fields());
        let ts = typescript_client(&doc);
        assert!(ts.contains("export interface Product {"));
        assert!(ts.contains("  name: string;"));
        assert!(ts.contains("  note?: string;"));
        assert!(ts.contains(
            "export async function listProduct(token: string, query: Record<string, string | number | boolean | undefined> = {}): Promise<Page<Product>> {"
        ));
        assert!(ts.contains(
            "export async function getProduct(token: string, id: string): Promise<Product> {"
        ));
        assert!(ts.contains("`/products/${encodeURIComponent(id)}`"));
        assert!(ts.contains(
            "export async function createProduct(token: string, body: Product): Promise<Product> {"
        ));
        assert!(ts.contains(
            "export async function deleteProduct(token: string, id: string): Promise<void> {"
        ));
    }

    #[test]
    fn docs_page_loads_the_document_next_to_it() {
        assert!(DOCS_HTML.contains(r#"fetch("openapi.json")"#));
    }

    fn fields() -> Vec<OpenApiField> {
        vec![
            OpenApiField {
                name: "id",
                json_type: Some("string"),
                format: None,
                required: true,
                filterable: false,
            },
            OpenApiField {
                name: "name",
                json_type: Some("string"),
                format: None,
                required: true,
                filterable: true,
            },
            OpenApiField {
                name: "price",
                json_type: Some("integer"),
                format: None,
                required: true,
                filterable: true,
            },
            OpenApiField {
                name: "note",
                json_type: Some("string"),
                format: None,
                required: false,
                filterable: true,
            },
        ]
    }

    #[test]
    fn document_describes_every_crud_route() {
        let doc = document("Products", "/products", "Product", &fields());
        let paths = &doc["paths"];
        assert!(paths["/products"]["get"].is_object());
        assert!(paths["/products"]["post"].is_object());
        assert!(paths["/products/{id}"]["get"].is_object());
        assert!(paths["/products/{id}"]["put"].is_object());
        assert!(paths["/products/{id}"]["delete"].is_object());
    }

    #[test]
    fn required_fields_and_refs_are_consistent() {
        let doc = document("Products", "/products", "Product", &fields());
        let schema = &doc["components"]["schemas"]["Product"];
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(required, ["id", "name", "price"]);
        assert_eq!(
            doc["paths"]["/products"]["post"]["requestBody"]["content"]["application/json"]["schema"]
                ["$ref"],
            "#/components/schemas/Product"
        );
    }

    #[test]
    fn list_filters_mirror_the_generated_filter() {
        let doc = document("Products", "/products", "Product", &fields());
        let names: Vec<&str> = doc["paths"]["/products"]["get"]["parameters"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        for expected in [
            "page",
            "per_page",
            "name",
            "name_contains",
            "name_prefix",
            "price",
            "price_min",
            "price_max",
        ] {
            assert!(names.contains(&expected), "missing {expected}: {names:?}");
        }
        assert!(!names.contains(&"id"), "ids are not list filters");
    }

    #[test]
    fn every_operation_requires_a_bearer_token() {
        let doc = document("Products", "/products", "Product", &fields());
        assert_eq!(doc["security"][0]["bearerAuth"], json!([]));
        assert_eq!(
            doc["components"]["securitySchemes"]["bearerAuth"]["scheme"],
            "bearer"
        );
    }
}
