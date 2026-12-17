//! Posting a sale to the ledger: which accounts a tenant's sales post to (decided 2026-12-16: per-tenant
//! configuration, not fixed in the engine; `pos.md` 7).
//!
//! A sale posts its revenue (subtotal less discount), its tax payable, and each tender's clearing or
//! liability account. The lines come out as debits and credits, in the shape the GL journal takes
//! (`{account, side, amount}`), and they must balance.
//!
//! The POS engine does not know the GL. The host supplies a [`SalePosting`], which posts the lines to
//! the tenant's journal; `erp-server` implements it over the GL engine.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tpt_erp_primitives::{Money, Usd};

use crate::tender::{Tender, TenderKind};

/// Where a sale's, return's or exchange's lines are posted. An error refuses the operation: one the
/// ledger did not take is not kept.
pub trait SalePosting: Send + Sync {
    /// Post one balanced transaction of lines, with `memo`.
    fn post_sale(&self, lines: &[PostingLine], memo: &str) -> Result<(), String>;
}

/// The accounts a POS engine posts its sales with, and the poster that writes them.
#[derive(Clone)]
pub struct PostingConfig {
    pub accounts: LedgerAccounts,
    pub poster: Arc<dyn SalePosting>,
}

/// The account codes one tenant's sales post to. Every field is required and must not be blank.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LedgerAccounts {
    /// Debited by a cash tender.
    pub cash: String,
    /// Debited by a card tender: the clearing account until the gateway settles.
    pub card_clearing: String,
    /// Debited by a gift card tender, which takes down the gift card liability.
    pub gift_card_liability: String,
    /// Debited by a store credit tender, which takes down the credit liability.
    pub store_credit_liability: String,
    /// Credited with the sale's revenue: subtotal less discount, before tax.
    pub revenue: String,
    /// Credited with the sale's tax.
    pub tax_payable: String,
}

impl LedgerAccounts {
    /// Check that every account code is present. The error names the first blank one.
    pub fn validate(&self) -> Result<(), LedgerError> {
        let fields = [
            ("cash", &self.cash),
            ("card_clearing", &self.card_clearing),
            ("gift_card_liability", &self.gift_card_liability),
            ("store_credit_liability", &self.store_credit_liability),
            ("revenue", &self.revenue),
            ("tax_payable", &self.tax_payable),
        ];
        match fields.iter().find(|(_, code)| code.trim().is_empty()) {
            Some((name, _)) => Err(LedgerError::BlankAccount(name)),
            None => Ok(()),
        }
    }

    /// The account a tender of this kind posts its amount to.
    fn account_for(&self, kind: TenderKind) -> &str {
        match kind {
            TenderKind::Cash => &self.cash,
            TenderKind::Card => &self.card_clearing,
            TenderKind::GiftCard => &self.gift_card_liability,
            TenderKind::StoreCredit => &self.store_credit_liability,
        }
    }
}

/// Which side of the ledger a line is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Debit,
    Credit,
}

/// One line of a sale's posting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostingLine {
    pub account: String,
    pub side: Side,
    pub amount: Money<Usd>,
}

/// Why a sale cannot be posted.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum LedgerError {
    #[error("the ledger account for {0} is blank")]
    BlankAccount(&'static str),
    /// The debits and credits differ: the sale's tenders do not match its total.
    #[error("the sale does not balance: debits {debits}, credits {credits}")]
    Unbalanced {
        debits: Money<Usd>,
        credits: Money<Usd>,
    },
    /// A return's refund cannot be divided between revenue and tax.
    #[error("the refund cannot be split between revenue and tax: {0}")]
    Split(String),
}

/// The posting lines for one sale. Zero-amount lines are left out.
///
/// `subtotal` and `discount` give the revenue (subtotal less discount); `tax` is the tax payable; the
/// `tenders` are the applied tenders, each debited to its own account. The lines must balance, so a
/// sale whose tenders do not add up to its total is an error, not a posting.
pub fn sale_postings(
    accounts: &LedgerAccounts,
    subtotal: Money<Usd>,
    discount: Money<Usd>,
    tax: Money<Usd>,
    tenders: &[Tender],
) -> Result<Vec<PostingLine>, LedgerError> {
    accounts.validate()?;
    let revenue = subtotal - discount;

    let mut lines = Vec::with_capacity(tenders.len() + 2);
    let mut debits = Money::<Usd>::zero();
    for tender in tenders.iter().filter(|t| t.amount > Money::zero()) {
        debits += tender.amount;
        lines.push(PostingLine {
            account: accounts.account_for(tender.kind).to_string(),
            side: Side::Debit,
            amount: tender.amount,
        });
    }

    let mut credits = Money::<Usd>::zero();
    for (account, amount) in [(&accounts.revenue, revenue), (&accounts.tax_payable, tax)] {
        if amount > Money::zero() {
            credits += amount;
            lines.push(PostingLine {
                account: account.clone(),
                side: Side::Credit,
                amount,
            });
        }
    }

    if debits != credits {
        return Err(LedgerError::Unbalanced { debits, credits });
    }
    Ok(lines)
}

/// The posting lines for a return, which reverses part of a sale.
///
/// The refund is divided between the sale's revenue and tax in the same proportion as they make up
/// the sale's total. Those parts are debited (reversing the sale), and each refund tender is credited
/// to its account: a cash refund takes cash back out, a card refund the card clearing account, and an
/// exchange's store credit the store credit liability. A refund of nothing posts nothing.
pub fn return_postings(
    accounts: &LedgerAccounts,
    revenue: Money<Usd>,
    tax: Money<Usd>,
    refund: Money<Usd>,
    refund_tenders: &[Tender],
) -> Result<Vec<PostingLine>, LedgerError> {
    accounts.validate()?;
    if refund <= Money::zero() {
        return Ok(Vec::new());
    }
    let weight = |amount: Money<Usd>| {
        crate::tender::weight(amount).map_err(|e| LedgerError::Split(e.to_string()))
    };
    let parts = refund
        .allocate(&[weight(revenue)?, weight(tax)?])
        .map_err(|e| LedgerError::Split(e.to_string()))?;
    let (revenue_part, tax_part) = (parts[0], parts[1]);

    let mut lines = Vec::with_capacity(refund_tenders.len() + 2);
    let mut debits = Money::<Usd>::zero();
    for (account, amount) in [
        (&accounts.revenue, revenue_part),
        (&accounts.tax_payable, tax_part),
    ] {
        if amount > Money::zero() {
            debits += amount;
            lines.push(PostingLine {
                account: account.clone(),
                side: Side::Debit,
                amount,
            });
        }
    }

    let mut credits = Money::<Usd>::zero();
    for tender in refund_tenders.iter().filter(|t| t.amount > Money::zero()) {
        credits += tender.amount;
        lines.push(PostingLine {
            account: accounts.account_for(tender.kind).to_string(),
            side: Side::Credit,
            amount: tender.amount,
        });
    }

    if debits != credits {
        return Err(LedgerError::Unbalanced { debits, credits });
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accounts() -> LedgerAccounts {
        LedgerAccounts {
            cash: "1000".into(),
            card_clearing: "1100".into(),
            gift_card_liability: "2300".into(),
            store_credit_liability: "2310".into(),
            revenue: "4000".into(),
            tax_payable: "2200".into(),
        }
    }

    fn tender(kind: TenderKind, major: i64) -> Tender {
        Tender {
            kind,
            amount: Money::from_major(major),
            card: None,
        }
    }

    #[test]
    fn a_split_sale_posts_balanced_lines_to_the_tenants_accounts() {
        // Subtotal 10, discount 1, tax 1: revenue 9, tax 1, total 10, paid 6 cash and 4 card.
        let lines = sale_postings(
            &accounts(),
            Money::from_major(10),
            Money::from_major(1),
            Money::from_major(1),
            &[tender(TenderKind::Cash, 6), tender(TenderKind::Card, 4)],
        )
        .expect("a balanced sale posts");

        assert_eq!(lines.len(), 4);
        assert!(lines.contains(&PostingLine {
            account: "1000".into(),
            side: Side::Debit,
            amount: Money::from_major(6),
        }));
        assert!(lines.contains(&PostingLine {
            account: "1100".into(),
            side: Side::Debit,
            amount: Money::from_major(4),
        }));
        assert!(lines.contains(&PostingLine {
            account: "4000".into(),
            side: Side::Credit,
            amount: Money::from_major(9),
        }));
        assert!(lines.contains(&PostingLine {
            account: "2200".into(),
            side: Side::Credit,
            amount: Money::from_major(1),
        }));
    }

    #[test]
    fn a_sale_whose_tenders_miss_its_total_does_not_post() {
        let error = sale_postings(
            &accounts(),
            Money::from_major(10),
            Money::zero(),
            Money::from_major(1),
            &[tender(TenderKind::Cash, 5)],
        )
        .unwrap_err();
        assert!(matches!(error, LedgerError::Unbalanced { .. }), "{error}");
    }

    #[test]
    fn a_blank_account_code_is_refused_before_any_line_is_built() {
        let mut blank = accounts();
        blank.tax_payable = "  ".into();
        assert_eq!(
            blank.validate(),
            Err(LedgerError::BlankAccount("tax_payable"))
        );
    }

    #[test]
    fn a_return_reverses_revenue_and_tax_and_credits_the_refund_accounts() {
        // Sale: revenue 9, tax 1 (total 10), paid cash. Return the whole sale: refund 10 back to cash.
        let lines = return_postings(
            &accounts(),
            Money::from_major(9),
            Money::from_major(1),
            Money::from_major(10),
            &[tender(TenderKind::Cash, 10)],
        )
        .expect("a balanced return posts");

        assert_eq!(lines.len(), 3);
        assert!(lines.contains(&PostingLine {
            account: "4000".into(),
            side: Side::Debit,
            amount: Money::from_major(9),
        }));
        assert!(lines.contains(&PostingLine {
            account: "2200".into(),
            side: Side::Debit,
            amount: Money::from_major(1),
        }));
        assert!(lines.contains(&PostingLine {
            account: "1000".into(),
            side: Side::Credit,
            amount: Money::from_major(10),
        }));
    }

    #[test]
    fn an_exchange_credit_lands_in_the_store_credit_liability() {
        let lines = return_postings(
            &accounts(),
            Money::from_major(9),
            Money::from_major(1),
            Money::from_major(10),
            &[tender(TenderKind::StoreCredit, 10)],
        )
        .expect("a balanced exchange return posts");
        assert!(lines.contains(&PostingLine {
            account: "2310".into(),
            side: Side::Credit,
            amount: Money::from_major(10),
        }));
    }

    #[test]
    fn a_refund_of_nothing_posts_nothing() {
        let lines = return_postings(
            &accounts(),
            Money::from_major(9),
            Money::from_major(1),
            Money::zero(),
            &[],
        )
        .expect("a zero refund is not an error");
        assert!(lines.is_empty());
    }
}
