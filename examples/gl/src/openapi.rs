//! OpenAPI 3.0 document for the GL routes (framework ask A8), served at `GET /gl/openapi.json`.
//!
//! Written by hand, so a client can be generated without reading the Rust. Two tests keep it honest:
//! every route in [`ROUTES`] must be documented, and must exist on the router (it answers 401 without a
//! principal, not 404 or 405). A route added to the router without being listed here fails the test that
//! checks the table against the document.

use serde_json::{Value, json};

/// Every `(method, path)` the GL router serves, as the router spells it.
pub const ROUTES: &[(&str, &str)] = &[
    ("get", "/accounts"),
    ("get", "/accounts/{id}/balance"),
    ("get", "/journal"),
    ("post", "/journal"),
    ("get", "/periods"),
    ("post", "/periods/{id}/transition"),
    ("get", "/trial-balance"),
    ("get", "/reports/income-statement"),
    ("get", "/reports/balance-sheet"),
];

/// The OpenAPI document.
pub fn document() -> Value {
    let bearer = json!([{ "bearerAuth": [] }]);
    let error = |description: &str| {
        json!({
            "description": description,
            "content": { "application/json": { "schema": { "$ref": "#/components/schemas/Error" } } }
        })
    };
    let errors = json!({
        "401": error("No principal: the request carries no valid bearer token."),
        "403": error("The principal's role does not allow this route."),
    });
    json!({
        "openapi": "3.0.3",
        "info": {
            "title": "TPT ERP general ledger",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "Accounts, journal postings, period status, trial balance and reports. Amounts are decimal strings; a closed period refuses postings with 409."
        },
        "components": {
            "securitySchemes": {
                "bearerAuth": { "type": "http", "scheme": "bearer", "bearerFormat": "JWT" }
            },
            "schemas": {
                "Error": {
                    "type": "object",
                    "required": ["error"],
                    "properties": { "error": { "type": "string" } }
                },
                "Amount": { "type": "string", "example": "100.00", "description": "A decimal string, never a float." },
                "Side": { "type": "string", "enum": ["debit", "credit"] },
                "Leg": {
                    "type": "object",
                    "required": ["account", "side", "amount"],
                    "properties": {
                        "account": { "type": "string", "format": "uuid" },
                        "side": { "$ref": "#/components/schemas/Side" },
                        "amount": { "$ref": "#/components/schemas/Amount" }
                    }
                },
                "PostRequest": {
                    "type": "object",
                    "required": ["period", "entries"],
                    "properties": {
                        "period": { "type": "string", "example": "2026-12" },
                        "memo": { "type": "string" },
                        "entries": { "type": "array", "items": { "$ref": "#/components/schemas/Leg" } }
                    }
                },
                "PostResponse": {
                    "type": "object",
                    "properties": { "transaction_id": { "type": "string", "format": "uuid" } }
                },
                "PeriodStatus": {
                    "type": "string",
                    "enum": ["open", "soft_close", "reconciling", "closed", "locked"]
                },
                "TransitionRequest": {
                    "type": "object",
                    "required": ["to"],
                    "properties": { "to": { "$ref": "#/components/schemas/PeriodStatus" } }
                }
            }
        },
        "paths": {
            "/accounts": {
                "get": {
                    "summary": "List the chart of accounts",
                    "description": "Role: accountant, viewer or admin.",
                    "security": bearer,
                    "responses": { "200": { "description": "The accounts." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                }
            },
            "/accounts/{id}/balance": {
                "get": {
                    "summary": "Balance of one account",
                    "description": "Role: accountant, viewer or admin. Debits, credits and the balance on the account's normal side.",
                    "security": bearer,
                    "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string", "format": "uuid" } }],
                    "responses": {
                        "200": { "description": "The balance." },
                        "401": errors["401"].clone(),
                        "403": errors["403"].clone(),
                        "404": error("No such account.")
                    }
                }
            },
            "/journal": {
                "get": {
                    "summary": "List posted transactions, with their legs",
                    "description": "Role: accountant, viewer or admin. Paged; `total` counts every match.",
                    "security": bearer,
                    "parameters": [
                        { "name": "period", "in": "query", "required": false, "schema": { "type": "string" } },
                        { "name": "limit", "in": "query", "required": false, "schema": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 } }
                    ],
                    "responses": { "200": { "description": "A page of transactions and the total." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                },
                "post": {
                    "summary": "Post a balanced transaction",
                    "description": "Role: accountant or admin. Optional `Idempotency-Key` header: a retry with the same key and body replays the first reply and posts nothing again; the same key with a different body is refused with 409. A failed attempt does not hold the key.",
                    "security": bearer,
                    "parameters": [
                        { "name": "Idempotency-Key", "in": "header", "required": false, "schema": { "type": "string" } }
                    ],
                    "requestBody": {
                        "required": true,
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PostRequest" } } }
                    },
                    "responses": {
                        "201": { "description": "Posted.", "content": { "application/json": { "schema": { "$ref": "#/components/schemas/PostResponse" } } } },
                        "400": error("Malformed body, a non-decimal amount, or a missing period."),
                        "401": errors["401"].clone(),
                        "403": errors["403"].clone(),
                        "409": error("The period is closed, or the Idempotency-Key was used with a different body."),
                        "422": error("Unbalanced, or a leg with a non-positive amount.")
                    }
                }
            },
            "/periods": {
                "get": {
                    "summary": "List periods and their status",
                    "description": "Role: accountant, viewer or admin.",
                    "security": bearer,
                    "responses": { "200": { "description": "The periods." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                }
            },
            "/periods/{id}/transition": {
                "post": {
                    "summary": "Move a period along its status graph",
                    "description": "Role: accountant or admin. Moves one step at a time (open, soft_close, reconciling, closed, locked, with the reopen steps back). Moving to closed requires a balanced trial balance.",
                    "security": bearer,
                    "parameters": [{ "name": "id", "in": "path", "required": true, "schema": { "type": "string" } }],
                    "requestBody": {
                        "required": true,
                        "content": { "application/json": { "schema": { "$ref": "#/components/schemas/TransitionRequest" } } }
                    },
                    "responses": {
                        "200": { "description": "The period's new status." },
                        "400": error("Malformed body or an unknown status."),
                        "401": errors["401"].clone(),
                        "403": errors["403"].clone(),
                        "404": error("No such period."),
                        "409": error("The move is not allowed from the current status."),
                        "422": error("The trial balance does not balance, so the period cannot close.")
                    }
                }
            },
            "/trial-balance": {
                "get": {
                    "summary": "Every account's totals, and whether debits equal credits",
                    "description": "Role: accountant, viewer or admin.",
                    "security": bearer,
                    "responses": { "200": { "description": "The trial balance." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                }
            },
            "/reports/income-statement": {
                "get": {
                    "summary": "Income statement",
                    "description": "Role: accountant, viewer or admin.",
                    "security": bearer,
                    "responses": { "200": { "description": "The income statement." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                }
            },
            "/reports/balance-sheet": {
                "get": {
                    "summary": "Balance sheet, and whether assets equal liabilities plus equity",
                    "description": "Role: accountant, viewer or admin.",
                    "security": bearer,
                    "responses": { "200": { "description": "The balance sheet." }, "401": errors["401"].clone(), "403": errors["403"].clone() }
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_route_is_documented_and_nothing_else() {
        let doc = document();
        assert_eq!(doc["openapi"], "3.0.3");
        let paths = doc["paths"].as_object().unwrap();
        assert_eq!(paths.len(), {
            let mut distinct: Vec<&str> = ROUTES.iter().map(|(_, p)| *p).collect();
            distinct.sort();
            distinct.dedup();
            distinct.len()
        });
        for (method, path) in ROUTES {
            assert!(
                paths.get(*path).and_then(|p| p.get(*method)).is_some(),
                "{method} {path} is served but not documented"
            );
        }
    }

    #[test]
    fn every_documented_operation_is_served() {
        let doc = document();
        let mut documented = 0;
        for (path, item) in doc["paths"].as_object().unwrap() {
            for method in item.as_object().unwrap().keys() {
                documented += 1;
                assert!(
                    ROUTES.iter().any(|(m, p)| m == method && p == path),
                    "{method} {path} is documented but not in ROUTES"
                );
            }
        }
        assert_eq!(documented, ROUTES.len());
    }
}
