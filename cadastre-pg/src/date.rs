//! Dates calendaires (sans dépendance externe)

use std::fmt;

use anyhow::{bail, Result};

/// Une date calendaire valide
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    year: u16,
    month: u8,
    day: u8,
}

impl Date {
    /// Construit une date si elle existe dans le calendrier grégorien
    pub fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        let leap =
            (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
        let days = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 if leap => 29,
            2 => 28,
            _ => return None,
        };
        (year >= 1 && (1..=days).contains(&day)).then_some(Self { year, month, day })
    }

    /// Format EDIGEO `AAAAMMJJ`
    pub fn from_compact(text: &str) -> Option<Self> {
        if text.len() != 8 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        Self::new(
            text[0..4].parse().ok()?,
            text[4..6].parse().ok()?,
            text[6..8].parse().ok()?,
        )
    }

    /// Format `JJ/MM/AAAA`
    pub fn from_french(text: &str) -> Option<Self> {
        let mut parts = text.split('/');
        let (day, month, year) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || year.len() != 4 || !all_digits(&[day, month, year]) {
            return None;
        }
        Self::new(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)
    }

    /// Format ISO `AAAA-MM-JJ`
    pub fn from_iso(text: &str) -> Option<Self> {
        let mut parts = text.split('-');
        let (year, month, day) = (parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || year.len() != 4 || !all_digits(&[day, month, year]) {
            return None;
        }
        Self::new(year.parse().ok()?, month.parse().ok()?, day.parse().ok()?)
    }

    /// Date d'un attribut EDIGEO. Les trois écritures se rencontrent dans les
    /// données de la DGFiP, parfois pour un même attribut.
    pub fn from_attribute(text: &str) -> Option<Self> {
        Self::from_compact(text)
            .or_else(|| Self::from_french(text))
            .or_else(|| Self::from_iso(text))
    }

    /// Millésime saisi par l'utilisateur : `AAAA-MM` (premier jour du mois) ou `AAAA-MM-JJ`
    pub fn parse_millesime(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.trim().split('-').collect();
        let numbers: Option<Vec<u16>> = parts
            .iter()
            .map(|p| {
                p.bytes()
                    .all(|b| b.is_ascii_digit())
                    .then(|| p.parse().ok())
                    .flatten()
            })
            .collect();
        let date = match (parts.as_slice(), numbers.as_deref()) {
            ([y, m], Some([year, month])) if y.len() == 4 && m.len() == 2 => {
                Self::new(*year, *month as u8, 1)
            }
            ([y, m, d], Some([year, month, day]))
                if y.len() == 4 && m.len() == 2 && d.len() == 2 =>
            {
                Self::new(*year, *month as u8, *day as u8)
            }
            _ => None,
        };
        match date {
            Some(date) if (1900..=2200).contains(&date.year) => Ok(date),
            _ => bail!("date « {text} » invalide (attendu : AAAA-MM ou AAAA-MM-JJ, ex. 2025-01)"),
        }
    }
}

impl fmt::Display for Date {
    /// Format ISO `AAAA-MM-JJ`
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }
}

/// Chaque partie est-elle faite de un ou deux chiffres (quatre pour l'année) ?
/// `str::parse` accepterait aussi un signe : `+1`.
fn all_digits(parts: &[&str]) -> bool {
    parts
        .iter()
        .all(|part| !part.is_empty() && part.len() <= 4 && part.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn millesime_formats() {
        assert_eq!(
            Date::parse_millesime("2025-01").unwrap().to_string(),
            "2025-01-01"
        );
        assert_eq!(
            Date::parse_millesime("2026-09-15").unwrap().to_string(),
            "2026-09-15"
        );
        for bad in [
            "2025",
            "2025-13",
            "2025-1",
            "25-01",
            "2025-02-30",
            "2025-01-01-01",
            "abcd-ef",
            "1800-01",
            "+025-01",
        ] {
            assert!(Date::parse_millesime(bad).is_err(), "{bad}");
        }
        assert!(
            Date::parse_millesime("2024-01").unwrap()
                < Date::parse_millesime("2024-01-02").unwrap()
        );
    }

    #[test]
    fn edigeo_and_french_formats() {
        assert_eq!(
            Date::from_compact("20080730").unwrap().to_string(),
            "2008-07-30"
        );
        assert_eq!(
            Date::from_compact("20240229").unwrap().to_string(),
            "2024-02-29"
        );
        assert!(Date::from_compact("20230229").is_none());
        assert!(Date::from_compact("2008073").is_none());
        assert!(Date::from_compact("00000000").is_none());
        assert_eq!(
            Date::from_french("30/07/2008").unwrap().to_string(),
            "2008-07-30"
        );
        assert!(Date::from_french("31/04/2008").is_none());
        assert!(Date::from_french("2008-07-30").is_none());
        // Pas de signe : `str::parse` l'accepterait
        assert!(Date::from_french("+1/+1/+202").is_none());
        assert!(Date::from_iso("+202-+1-+1").is_none());
        assert!(Date::from_iso("2008-7-30").is_some());
        for text in ["20040813", "13/08/2004", "2004-08-13"] {
            assert_eq!(
                Date::from_attribute(text).unwrap().to_string(),
                "2004-08-13"
            );
        }
        assert!(Date::from_attribute("13.08.2004").is_none());
    }
}
