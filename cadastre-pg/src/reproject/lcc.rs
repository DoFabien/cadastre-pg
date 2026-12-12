//! Projection conique conforme de Lambert à deux parallèles (Lambert-93, CC42 à CC50)

use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};

use super::{A, F};

/// Paramètres précalculés d'une projection conique conforme de Lambert sur GRS80
#[derive(Debug, Clone)]
pub struct Lcc {
    /// Excentricité
    e: f64,
    /// Exposant de la projection
    n: f64,
    /// a × F
    af: f64,
    /// Rayon du parallèle origine
    rho0: f64,
    /// Longitude origine (radians)
    lon0: f64,
    x0: f64,
    y0: f64,
}

impl Lcc {
    /// Latitudes et longitude en degrés, fausses coordonnées en mètres
    pub fn new(lat0: f64, lon0: f64, lat1: f64, lat2: f64, x0: f64, y0: f64) -> Self {
        let e = (2.0 * F - F * F).sqrt();
        let m = |lat: f64| lat.cos() / (1.0 - e * e * lat.sin().powi(2)).sqrt();
        let (lat0, lat1, lat2) = (lat0.to_radians(), lat1.to_radians(), lat2.to_radians());

        let (t0, t1, t2) = (ts(lat0, e), ts(lat1, e), ts(lat2, e));
        let n = (m(lat1).ln() - m(lat2).ln()) / (t1.ln() - t2.ln());
        let af = A * m(lat1) / (n * t1.powf(n));

        Self {
            e,
            n,
            af,
            rho0: af * t0.powf(n),
            lon0: lon0.to_radians(),
            x0,
            y0,
        }
    }

    /// (longitude, latitude) en radians → (x, y)
    pub fn forward(&self, lon: f64, lat: f64) -> (f64, f64) {
        let rho = self.af * ts(lat, self.e).powf(self.n);
        let theta = self.n * (lon - self.lon0);
        (
            self.x0 + rho * theta.sin(),
            self.y0 + self.rho0 - rho * theta.cos(),
        )
    }

    /// (x, y) → (longitude, latitude) en radians
    pub fn inverse(&self, x: f64, y: f64) -> (f64, f64) {
        let dx = x - self.x0;
        let dy = self.rho0 - (y - self.y0);
        // Pour un cône ouvert vers le sud (n < 0), on raisonne sur le point opposé
        let (dx, dy) = if self.n < 0.0 { (-dx, -dy) } else { (dx, dy) };
        let rho = dx.hypot(dy).copysign(self.n);
        let theta = dx.atan2(dy);
        let t = (rho / self.af).powf(1.0 / self.n);

        // Latitude par itérations de point fixe (converge en 4 à 5 tours)
        let mut lat = FRAC_PI_2 - 2.0 * t.atan();
        for _ in 0..12 {
            let es = self.e * lat.sin();
            let next = FRAC_PI_2 - 2.0 * (t * ((1.0 - es) / (1.0 + es)).powf(self.e / 2.0)).atan();
            let done = (next - lat).abs() < 1e-14;
            lat = next;
            if done {
                break;
            }
        }

        (theta / self.n + self.lon0, lat)
    }
}

/// Fonction `t` de Snyder : tan(π/4 − φ/2) / ((1 − e sin φ) / (1 + e sin φ))^(e/2)
fn ts(lat: f64, e: f64) -> f64 {
    let es = e * lat.sin();
    (FRAC_PI_4 - lat / 2.0).tan() / ((1.0 - es) / (1.0 + es)).powf(e / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lambert93_origin() {
        let p = Lcc::new(46.5, 3.0, 44.0, 49.0, 700_000.0, 6_600_000.0);
        let (x, y) = p.forward(3.0_f64.to_radians(), 46.5_f64.to_radians());
        assert!((x - 700_000.0).abs() < 1e-6 && (y - 6_600_000.0).abs() < 1e-6);
        let (lon, lat) = p.inverse(700_000.0, 6_600_000.0);
        assert!((lon.to_degrees() - 3.0).abs() < 1e-12);
        assert!((lat.to_degrees() - 46.5).abs() < 1e-12);
    }

    #[test]
    fn lambert93_official_constants() {
        // Constantes publiées par l'IGN (NTG 71) : n et C
        let p = Lcc::new(46.5, 3.0, 44.0, 49.0, 700_000.0, 6_600_000.0);
        assert!((p.n - 0.725_607_765_053_267).abs() < 1e-12);
        assert!((p.af - 11_754_255.426_096).abs() < 1e-3);
    }
}
