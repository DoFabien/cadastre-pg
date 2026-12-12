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
//! | 4326 | WGS 84 (longitude, latitude en degrés) |
//! | 3857 | WGS 84 / Pseudo-Mercator |
//!
//! Tous ces systèmes reposent sur des réalisations de l'ITRS : le passage de
//! l'un à l'autre ne demande aucun changement de datum (c'est aussi ce que fait
//! PROJ, à qui les résultats sont comparés dans les tests, écart < 0,1 mm).
//!
//! Pour tout autre système, importer dans l'un de ceux-ci puis utiliser
//! `ST_Transform` dans PostGIS.

mod lcc;
mod tmerc;

use anyhow::{bail, Result};
use geo::{Coord, Geometry, MapCoords};

use lcc::Lcc;
use tmerc::TransverseMercator;

/// Demi-grand axe de l'ellipsoïde GRS80 (identique à WGS 84)
const A: f64 = 6_378_137.0;
/// Aplatissement de l'ellipsoïde GRS80
const F: f64 = 1.0 / 298.257_222_101;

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
            5490 | 32620 => Self::Tm(TransverseMercator::utm(20, false)),
            4467 | 32621 => Self::Tm(TransverseMercator::utm(21, false)),
            2972 | 32622 => Self::Tm(TransverseMercator::utm(22, false)),
            4471 | 32738 => Self::Tm(TransverseMercator::utm(38, true)),
            2975 | 32740 => Self::Tm(TransverseMercator::utm(40, true)),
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

/// Transformation d'un système de coordonnées vers un autre
pub struct Reprojector {
    source: u32,
    target: u32,
    /// Systèmes source et cible ; `None` s'ils sont identiques
    systems: Option<(Crs, Crs)>,
}

impl Reprojector {
    /// Prépare la transformation de `source` vers `target` (codes EPSG)
    pub fn new(source: u32, target: u32) -> Result<Self> {
        let systems = if source == target {
            None
        } else if let (Some(from), Some(to)) = (Crs::from_epsg(source), Crs::from_epsg(target)) {
            Some((from, to))
        } else {
            bail!(
                "reprojection EPSG:{source} → EPSG:{target} non prise en charge. Systèmes gérés : \
                 2154 (Lambert-93), 3942 à 3950 (CC42 à CC50), 5490, 2972, 2975, 4471, 4467 \
                 (UTM outre-mer), 4326 (WGS 84) et 3857. Pour un autre système, utilisez \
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
        let Some((from, to)) = &self.systems else {
            return Ok((x, y));
        };
        let (lon, lat) = from.unproject(x, y);
        let (tx, ty) = to.project(lon, lat);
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

    /// Valeurs de référence calculées par PostGIS 3.4 / PROJ 7.2 :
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
            let tol = tolerance(source);
            assert!(
                (bx - x).abs() < tol && (by - y).abs() < tol,
                "aller-retour EPSG:{source} ↔ EPSG:{target} : ({x}, {y}) → ({bx}, {by})"
            );
        }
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
