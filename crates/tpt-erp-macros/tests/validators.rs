//! Runtime behaviour of `#[validate(...)]` on `#[derive(TptEntity)]`.
//!
//! Mismatched validators (for example `email` on an integer) are a compile error; that is
//! enforced by the derive itself, so it is not exercised here.

use tpt_erp_entity::{EntityTable, TptEntity, Validatable, ValidationError};
use tpt_erp_primitives::{Entity, Id};

impl Entity for Account {}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, TptEntity)]
#[tpt_entity(table = "accounts")]
struct Account {
    #[id]
    id: Id<Account>,
    #[validate(email)]
    email: String,
    #[validate(len(min = 1, max = 5))]
    nick: String,
    #[validate(range(min = 0, max = 100))]
    score: i32,
    #[validate(range(min = 0, max = 1000))]
    level: u128,
    #[validate(required)]
    code: Option<String>,
}

fn account() -> Account {
    Account {
        id: Id::<Account>::new(),
        email: "ada@example.com".into(),
        nick: "ada".into(),
        score: 50,
        level: 10,
        code: Some("x".into()),
    }
}

#[test]
fn valid_entity_passes() {
    assert!(account().validate().is_ok());
    assert_eq!(Account::table_name(), "accounts");
}

#[test]
fn email_is_checked_with_the_strict_helper() {
    let mut a = account();
    a.email = "a@b".into();
    assert_eq!(a.validate(), Err(ValidationError::Email("email")));
}

#[test]
fn len_counts_characters_not_bytes() {
    // "héllo" is 5 characters but 6 UTF-8 bytes: within `max = 5`.
    let mut a = account();
    a.nick = "héllo".into();
    assert!(a.validate().is_ok());
    a.nick = "toolong".into();
    assert!(matches!(
        a.validate(),
        Err(ValidationError::Length("nick", 7, 1, 5))
    ));
}

#[test]
fn range_rejects_out_of_range_signed_values() {
    let mut a = account();
    a.score = 101;
    assert!(matches!(
        a.validate(),
        Err(ValidationError::Range("score", _, _, _))
    ));
}

/// `as i128` used to wrap `u128::MAX` into -1, which fell outside the range by accident in
/// some cases and inside it in others. `try_from` reports it as out of range explicitly.
#[test]
fn range_handles_values_beyond_i128() {
    let mut a = account();
    a.level = u128::MAX;
    match a.validate() {
        Err(ValidationError::Range("level", shown, _, _)) => {
            assert_eq!(shown, u128::MAX.to_string());
        }
        other => panic!("expected a range error, got {other:?}"),
    }
}

#[test]
fn required_option_is_enforced() {
    let mut a = account();
    a.code = None;
    assert_eq!(a.validate(), Err(ValidationError::Required("code")));
}
