//! Reprojection des géométries
//!
//! Les systèmes de coordonnées du cadastre français sont traités en Rust pur,
//! sans dépendance externe, dans les deux sens :
//!
//! | EPSG | Système |
//! |------|---------|
//! | 2154 | RGF93 / Lambert-93 |
//! | 3942 à 3950 | RGF93 / CC42 à CC50 |
//! | 5490 | RGAF09 / UTM 20N (Antilles) |
//! | 2972 | RGFG95 / UTM 22N (Guyane) |
//! | 2975 | RGR92 / UTM 40S (La Réunion) |
//! | 4471 | RGM04 / UTM 38S (Mayotte) |
//! | 4467 | RGSPM06 / UTM 21N (Saint-Pierre-et-Miquelon) |
//! | 2969 | Fort Marigot / UTM 20N (anciens millésimes, Saint-Martin et Saint-Barthélemy) |
//! | 2970 | Guadeloupe 1948 / UTM 20N (anciens millésimes) |
//! | 2973 | Martinique 1938 / UTM 20N (anciens millésimes) |
//! | 4326 | WGS 84 (longitude, latitude en degrés) |
//! | 3857 | WGS 84 / Pseudo-Mercator |
//!
//! Hormis 2969, 2970 et 2973, ces systèmes reposent sur des réalisations de
//! l'ITRS : le passage de l'un à l'autre ne demande aucun changement de datum
//! (c'est aussi ce que fait PROJ). Les anciens systèmes des Antilles passent par
//! RGAF09 avec une similitude à 7 paramètres (voir [`datum`]). Les résultats sont
//! comparés à PROJ dans les tests (écart < 0,1 mm).
//!
//! Pour tout autre système, importer dans l'un de ceux-ci puis utiliser
//! `ST_Transform` dans PostGIS.

mod datum;
mod lcc;
mod tmerc;

use anyhow::{bail, Result};
use geo::{Coord, Geometry, MapCoords};

use datum::{Datum, Helmert, INTERNATIONAL};

/// Communes de Saint-Barthélemy et de Saint-Martin (codes de la Guadeloupe et
/// codes actuels)
const FORT_MARIGOT_COMMUNES: [&str; 4] = ["97123", "97127", "97701", "97801"];

/// Système réel des coordonnées d'une archive.
///
/// Les anciens millésimes déclarent Saint-Martin et Saint-Barthélemy en
/// Guadeloupe 1948 (EPSG:2970), mais leurs coordonnées sont en Fort Marigot
/// (EPSG:2969) : lues en Guadeloupe 1948, les parcelles seraient décalées
/// d'environ 670 m par rapport aux millésimes en RGAF09 ; lues en Fort Marigot,
/// elles s'y superposent (1 cm à Saint-Barthélemy, 1,5 m à Saint-Martin, en
/// médiane, sur les parcelles inchangées entre 2017 et 2026).
pub fn source_epsg(declared: u32, commune: Option<&str>) -> u32 {
    match commune {
        Some(c) if declared == 2970 && FORT_MARIGOT_COMMUNES.contains(&c) => 2969,
        _ => declared,
    }
}
use lcc::Lcc;
use tmerc::TransverseMercator;

/// Demi-grand axe de l'ellipsoïde GRS80 (identique à WGS 84)
const A: f64 = 6_378_137.0;
/// Aplatissement de l'ellipsoïde GRS80
const F: f64 = 1.0 / 298.257_222_101;

/// Ellipsoïde de référence
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ellipsoid {
    /// Demi-grand axe (mètres)
    pub a: f64,
    /// Aplatissement
    pub f: f64,
}

/// GRS80, ellipsoïde des réalisations de l'ITRS (RGF93, RGAF09…)
pub(crate) const GRS80: Ellipsoid = Ellipsoid { a: A, f: F };

/// Système de coordonnées géré en interne
#[derive(Debug, Clone)]
enum Crs {
    /// Longitude / latitude en degrés
    Geographic,
    /// Pseudo-Mercator sphérique
    WebMercator,
    /// Conique conforme de Lambert
    Lcc(Lcc),
    /// Mercator transverse (UTM)
    Tm(TransverseMercator),
}

impl Crs {
    fn from_epsg(epsg: u32) -> Option<Self> {
        Some(match epsg {
            4326 => Self::Geographic,
            3857 => Self::WebMercator,
            2154 => Self::Lcc(Lcc::new(46.5, 3.0, 44.0, 49.0, 700_000.0, 6_600_000.0)),
            3942..=3950 => {
                let zone = f64::from(epsg - 3900);
                Self::Lcc(Lcc::new(
                    zone,
                    3.0,
                    zone - 0.75,
                    zone + 0.75,
                    1_700_000.0,
                    (zone - 41.0) * 1_000_000.0 + 200_000.0,
                ))
            }
            5490 | 32620 => Self::Tm(TransverseMercator::utm(20, false, GRS80)),
            4467 | 32621 => Self::Tm(TransverseMercator::utm(21, false, GRS80)),
            2972 | 32622 => Self::Tm(TransverseMercator::utm(22, false, GRS80)),
            4471 | 32738 => Self::Tm(TransverseMercator::utm(38, true, GRS80)),
            2975 | 32740 => Self::Tm(TransverseMercator::utm(40, true, GRS80)),
            2969 | 2970 | 2973 => Self::Tm(TransverseMercator::utm(20, false, INTERNATIONAL)),
            _ => return None,
        })
    }

    /// Coordonnées du système → (longitude, latitude) en radians
    fn unproject(&self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Self::Geographic => (x.to_radians(), y.to_radians()),
            Self::WebMercator => (
                x / A,
                2.0 * (y / A).exp().atan() - std::f64::consts::FRAC_PI_2,
            ),
            Self::Lcc(p) => p.inverse(x, y),
            Self::Tm(p) => p.inverse(x, y),
        }
    }

    /// (longitude, latitude) en radians → coordonnées du système
    fn project(&self, lon: f64, lat: f64) -> (f64, f64) {
        match self {
            Self::Geographic => (lon.to_degrees(), lat.to_degrees()),
            Self::WebMercator => (
                A * lon,
                A * (std::f64::consts::FRAC_PI_4 + lat / 2.0).tan().ln(),
            ),
            Self::Lcc(p) => p.forward(lon, lat),
            Self::Tm(p) => p.forward(lon, lat),
        }
    }
}

/// Systèmes source et cible, avec leurs éventuels changements de datum
struct Systems {
    from: Crs,
    /// Datum de la source → RGAF09
    from_datum: Option<Helmert>,
    /// RGAF09 → datum de la cible
    to_datum: Option<Helmert>,
    to: Crs,
}

/// Transformation d'un système de coordonnées vers un autre
pub struct Reprojector {
    source: u32,
    target: u32,
    /// `None` si la source et la cible sont identiques
    systems: Option<Systems>,
}

impl Reprojector {
    /// Prépare la transformation de `source` vers `target` (codes EPSG)
    pub fn new(source: u32, target: u32) -> Result<Self> {
        let systems = if source == target {
            None
        } else if let (Some(from), Some(to)) = (Crs::from_epsg(source), Crs::from_epsg(target)) {
            Some(Systems {
                from,
                from_datum: Datum::from_epsg(source).helmert(),
                to_datum: Datum::from_epsg(target).helmert(),
                to,
            })
        } else {
            bail!(
                "reprojection EPSG:{source} → EPSG:{target} non prise en charge. Systèmes gérés : \
                 2154 (Lambert-93), 3942 à 3950 (CC42 à CC50), 5490, 2972, 2975, 4471, 4467 \
                 (UTM outre-mer), 2969, 2970 et 2973 (anciens systèmes des Antilles), 4326 (WGS 84) \
                 et 3857. Pour un autre système, utilisez \
                 ST_Transform dans PostGIS."
            )
        };
        Ok(Self {
            source,
            target,
            systems,
        })
    }

    /// Les systèmes source et cible sont-ils identiques ?
    pub fn is_identity(&self) -> bool {
        self.systems.is_none()
    }

    /// Code EPSG source
    pub fn source(&self) -> u32 {
        self.source
    }

    /// Code EPSG cible
    pub fn target(&self) -> u32 {
        self.target
    }

    /// Transforme une coordonnée
    pub fn transform(&self, x: f64, y: f64) -> Result<(f64, f64)> {
        let Some(s) = &self.systems else {
            return Ok((x, y));
        };
        let (mut lon, mut lat) = s.from.unproject(x, y);
        if let Some(h) = &s.from_datum {
            (lon, lat) = h.forward(lon, lat);
        }
        if let Some(h) = &s.to_datum {
            (lon, lat) = h.inverse(lon, lat);
        }
        let (tx, ty) = s.to.project(lon, lat);
        if !(tx.is_finite() && ty.is_finite()) {
            bail!(
                "coordonnée ({x}, {y}) hors du domaine de EPSG:{} → EPSG:{}",
                self.source,
                self.target
            );
        }
        Ok((tx, ty))
    }

    /// Transforme une géométrie
    pub fn transform_geometry(&self, geometry: &Geometry) -> Result<Geometry> {
        if self.is_identity() {
            return Ok(geometry.clone());
        }
        geometry.try_map_coords(|c| {
            let (x, y) = self.transform(c.x, c.y)?;
            Ok(Coord { x, y })
        })
    }
}

/// Précision par défaut (nombre de décimales) pour un système cible :
/// 7 décimales en degrés (≈ 1 cm), 2 en mètres (1 cm)
pub fn default_precision(epsg: u32) -> u8 {
    if epsg == 4326 {
        7
    } else {
        2
    }
}

/// Arrondit les coordonnées d'une géométrie à `decimals` décimales
pub fn round_geometry(geometry: &Geometry, decimals: u8) -> Geometry {
    let factor = 10_f64.powi(i32::from(decimals));
    geometry.map_coords(|c| Coord {
        // `+ 0.0` évite les zéros négatifs
        x: (c.x * factor).round() / factor + 0.0,
        y: (c.y * factor).round() / factor + 0.0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Valeurs de référence calculées par PostGIS 3.4 / PROJ 7.2 (anciens
    /// systèmes des Antilles : PostGIS 3.7 / PROJ 9.6) :
    /// `ST_Transform(ST_SetSRID(ST_MakePoint(x, y), source), cible)`
    const REFERENCE: &[(u32, f64, f64, u32, f64, f64)] = &include!("reference_postgis.in");

    fn tolerance(epsg: u32) -> f64 {
        // 0,1 mm : en degrés ≈ 1e-9
        if epsg == 4326 {
            1e-9
        } else {
            1e-4
        }
    }

    #[test]
    fn matches_proj_reference_values() {
        assert!(REFERENCE.len() > 50);
        for &(source, x, y, target, ex, ey) in REFERENCE {
            let r = Reprojector::new(source, target).unwrap();
            let (tx, ty) = r.transform(x, y).unwrap();
            let tol = tolerance(target);
            assert!(
                (tx - ex).abs() < tol && (ty - ey).abs() < tol,
                "EPSG:{source} ({x}, {y}) → EPSG:{target} : obtenu ({tx}, {ty}), attendu ({ex}, {ey})"
            );
        }
    }

    #[test]
    fn round_trip_is_stable() {
        for &(source, x, y, target, _, _) in REFERENCE {
            let there = Reprojector::new(source, target).unwrap();
            let back = Reprojector::new(target, source).unwrap();
            let (tx, ty) = there.transform(x, y).unwrap();
            let (bx, by) = back.transform(tx, ty).unwrap();
            // Les anciens datums des Antilles s'inversent, comme dans PROJ, par la
            // transposée d'une matrice de rotation linéarisée : l'aller-retour
            // s'écarte de quelques millimètres (le carré des rotations × le rayon
            // terrestre). Le sens utile, ancien système → actuel, est exact.
            let legacy = [source, target]
                .iter()
                .any(|&e| Datum::from_epsg(e) != Datum::Itrs);
            let tol = match (legacy, source) {
                (true, 4326) => 1e-7, // ≈ 1 cm
                (true, _) => 1e-2,
                (false, _) => tolerance(source),
            };
            assert!(
                (bx - x).abs() < tol && (by - y).abs() < tol,
                "aller-retour EPSG:{source} ↔ EPSG:{target} : ({x}, {y}) → ({bx}, {by})"
            );
        }
    }

    #[test]
    fn fort_marigot_for_saint_martin_and_saint_barthelemy() {
        assert_eq!(source_epsg(2970, Some("97123")), 2969);
        assert_eq!(source_epsg(2970, Some("97127")), 2969);
        assert_eq!(source_epsg(2970, Some("97101")), 2970);
        assert_eq!(source_epsg(2970, None), 2970);
        // Une archive déjà en RGAF09 n'est pas touchée
        assert_eq!(source_epsg(5490, Some("97127")), 5490);
    }

    #[test]
    fn identity_and_unsupported() {
        let r = Reprojector::new(2154, 2154).unwrap();
        assert!(r.is_identity());
        assert_eq!(r.transform(1.5, 2.5).unwrap(), (1.5, 2.5));

        let error = Reprojector::new(2154, 27572).err().unwrap().to_string();
        assert!(error.contains("non prise en charge"), "{error}");
    }

    #[test]
    fn geometry_transform_and_rounding() {
        use geo::{line_string, polygon};
        let r = Reprojector::new(2154, 4326).unwrap();
        let poly: Geometry = polygon![
            (x: 878742.89, y: 6666481.24),
            (x: 878744.9, y: 6666435.83),
            (x: 878777.33, y: 6666483.23),
        ]
        .into();
        let Geometry::Polygon(p) = round_geometry(&r.transform_geometry(&poly).unwrap(), 7) else {
            panic!()
        };
        for c in &p.exterior().0 {
            assert!((c.x - 5.356).abs() < 0.01 && (c.y - 47.074).abs() < 0.01);
            assert_eq!((c.x * 1e7).round() / 1e7, c.x);
        }

        let line: Geometry = line_string![(x: -0.001, y: 1.005), (x: 2.25, y: 3.0)].into();
        let Geometry::LineString(l) = round_geometry(&line, 2) else {
            panic!()
        };
        assert!(l.0[0].x == 0.0 && l.0[0].x.is_sign_positive());
        assert_eq!(l.0[1], Coord { x: 2.25, y: 3.0 });
    }
}
