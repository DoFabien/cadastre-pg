//! Changements de datum pour les anciens systèmes des Antilles
//!
//! Guadeloupe 1948 (EPSG:2970), Martinique 1938 (EPSG:2973) et Fort Marigot
//! (EPSG:2969, Saint-Martin et Saint-Barthélemy), sur l'ellipsoïde international
//! de 1924, ne sont pas des réalisations de l'ITRS. On passe à RGAF09 par la
//! similitude à 7 paramètres de l'EPSG (convention « position vector »), puis
//! RGAF09 est traité comme les autres réalisations de l'ITRS (sans changement
//! de datum vers WGS 84, comme PROJ le fait pour EPSG:5490 → EPSG:4326).
//!
//! C'est la transformation qu'a appliquée la DGFiP en passant ces territoires en
//! RGAF09 : une même parcelle, inchangée entre un ancien millésime et un récent,
//! se retrouve à quelques millimètres près (médiane), contre une soixantaine de
//! centimètres avec les transformations directes vers WGS 84 que PROJ retient
//! pour EPSG:2970 → EPSG:4326. Le résultat est donc celui de PROJ pour
//! `ST_Transform(ST_Transform(g, 5490), cible)`.
//!
//! Les calculs suivent ceux de PROJ (`cart`, `helmert`), y compris la
//! transformation inverse par la transposée de la matrice de rotation.

use super::{Ellipsoid, GRS80};

/// Ellipsoïde international de 1924 (Hayford)
pub const INTERNATIONAL: Ellipsoid = Ellipsoid {
    a: 6_378_388.0,
    f: 1.0 / 297.0,
};

/// Système géodésique d'un système de coordonnées
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Datum {
    /// Réalisation de l'ITRS (RGF93, RGAF09, WGS 84…) : aucun changement de datum
    Itrs,
    /// Guadeloupe 1948 (Sainte-Anne)
    Guadeloupe1948,
    /// Martinique 1938 (Fort-Desaix)
    Martinique1938,
    /// Fort Marigot (Saint-Martin, Saint-Barthélemy)
    FortMarigot,
}

impl Datum {
    pub fn from_epsg(epsg: u32) -> Self {
        match epsg {
            2969 => Self::FortMarigot,
            2970 => Self::Guadeloupe1948,
            2973 => Self::Martinique1938,
            _ => Self::Itrs,
        }
    }

    /// Passage de ce datum à RGAF09 (`None` pour une réalisation de l'ITRS)
    pub fn helmert(self) -> Option<Helmert> {
        // Translations en mètres, rotations en secondes d'arc, échelle en ppm
        Some(match self {
            Self::Itrs => return None,
            // EPSG:5492, Guadeloupe 1948 to RGAF09 (1)
            Self::Guadeloupe1948 => Helmert::new(
                [-471.06, -3.212, -305.843],
                [0.4752, -0.9978, 0.2068],
                2.1353,
            ),
            // EPSG:5491, Martinique 1938 to RGAF09 (1)
            Self::Martinique1938 => Helmert::new(
                [127.744, 547.069, 118.359],
                [-3.1116, 4.9509, -0.8837],
                14.1012,
            ),
            // EPSG:5493, Fort Marigot to RGAF09 (1)
            Self::FortMarigot => Helmert::new(
                [151.613, 253.832, -429.084],
                [-0.0506, 0.0958, -0.5974],
                -0.3971,
            ),
        })
    }
}

/// Similitude à 7 paramètres entre un datum local (ellipsoïde international)
/// et RGAF09 (GRS80)
#[derive(Debug, Clone)]
pub struct Helmert {
    translation: [f64; 3],
    rotation: [[f64; 3]; 3],
    scale: f64,
}

impl Helmert {
    fn new(translation: [f64; 3], rotation_arcsec: [f64; 3], scale_ppm: f64) -> Self {
        let [rx, ry, rz] = rotation_arcsec.map(|r| (r / 3600.0).to_radians());
        Self {
            translation,
            // Rotations petites, matrice linéarisée (comme PROJ sans `+exact`)
            rotation: [[1.0, -rz, ry], [rz, 1.0, -rx], [-ry, rx, 1.0]],
            scale: 1.0 + scale_ppm * 1e-6,
        }
    }

    /// (longitude, latitude) en radians sur le datum local → RGAF09
    pub fn forward(&self, lon: f64, lat: f64) -> (f64, f64) {
        let p = to_cartesian(lon, lat, INTERNATIONAL);
        let r = &self.rotation;
        let q: [f64; 3] = std::array::from_fn(|i| {
            self.scale * (r[i][0] * p[0] + r[i][1] * p[1] + r[i][2] * p[2]) + self.translation[i]
        });
        to_geographic(q, GRS80)
    }

    /// (longitude, latitude) en radians sur RGAF09 → datum local
    pub fn inverse(&self, lon: f64, lat: f64) -> (f64, f64) {
        let q = to_cartesian(lon, lat, GRS80);
        let d: [f64; 3] = std::array::from_fn(|i| (q[i] - self.translation[i]) / self.scale);
        let r = &self.rotation;
        // Rotation inverse par la transposée
        let p: [f64; 3] = std::array::from_fn(|i| r[0][i] * d[0] + r[1][i] * d[1] + r[2][i] * d[2]);
        to_geographic(p, INTERNATIONAL)
    }
}

/// Coordonnées géographiques (radians, hauteur nulle) → géocentriques (mètres)
fn to_cartesian(lon: f64, lat: f64, ellipsoid: Ellipsoid) -> [f64; 3] {
    let e2 = ellipsoid.f * (2.0 - ellipsoid.f);
    let n = ellipsoid.a / (1.0 - e2 * lat.sin().powi(2)).sqrt();
    [
        n * lat.cos() * lon.cos(),
        n * lat.cos() * lon.sin(),
        n * (1.0 - e2) * lat.sin(),
    ]
}

/// Coordonnées géocentriques → (longitude, latitude) en radians ; la hauteur
/// est ignorée (comme le `push`/`pop` de la composante verticale dans PROJ)
fn to_geographic([x, y, z]: [f64; 3], ellipsoid: Ellipsoid) -> (f64, f64) {
    let e2 = ellipsoid.f * (2.0 - ellipsoid.f);
    let p = x.hypot(y);
    // Itération sur la hauteur : quelques tours suffisent près de la surface
    let mut lat = z.atan2(p * (1.0 - e2));
    for _ in 0..10 {
        let n = ellipsoid.a / (1.0 - e2 * lat.sin().powi(2)).sqrt();
        let h = p / lat.cos() - n;
        let next = z.atan2(p * (1.0 - e2 * n / (n + h)));
        let done = (next - lat).abs() < 1e-14;
        lat = next;
        if done {
            break;
        }
    }
    (y.atan2(x), lat)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cartesian_round_trip() {
        for (lon, lat) in [
            (-61.5_f64, 16.2_f64),
            (-61.0, 14.6),
            (2.35, 48.85),
            (55.5, -21.0),
        ] {
            let (lon, lat) = (lon.to_radians(), lat.to_radians());
            for ellipsoid in [INTERNATIONAL, GRS80] {
                let (l, p) = to_geographic(to_cartesian(lon, lat, ellipsoid), ellipsoid);
                assert!((l - lon).abs() < 1e-14 && (p - lat).abs() < 1e-14);
            }
        }
    }

    #[test]
    fn only_legacy_datums_shift() {
        assert!(Datum::from_epsg(5490).helmert().is_none());
        assert!(Datum::from_epsg(2154).helmert().is_none());
        assert_eq!(Datum::from_epsg(2969), Datum::FortMarigot);
        assert_eq!(Datum::from_epsg(2970), Datum::Guadeloupe1948);
        assert_eq!(Datum::from_epsg(2973), Datum::Martinique1938);
    }
}
