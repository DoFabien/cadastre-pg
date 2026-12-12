//! Projection Mercator transverse (UTM) par les séries de Krüger

use super::Ellipsoid;

/// Paramètres précalculés d'une projection Mercator transverse
#[derive(Debug, Clone)]
pub struct TransverseMercator {
    /// Longitude du méridien central (radians)
    lon0: f64,
    /// Rayon rectifiant × facteur d'échelle
    k0a: f64,
    /// Excentricité
    e: f64,
    x0: f64,
    y0: f64,
    alpha: [f64; 6],
    beta: [f64; 6],
}

impl TransverseMercator {
    /// Fuseau UTM `zone` sur l'ellipsoïde `ellipsoid`, hémisphère sud si `south`
    pub fn utm(zone: u32, south: bool, ellipsoid: Ellipsoid) -> Self {
        // Séries de Krüger à l'ordre 6 (Karney 2011), précision nanométrique
        // dans tout le fuseau
        let Ellipsoid { a, f } = ellipsoid;
        let n = f / (2.0 - f);
        let n2 = n * n;
        let n3 = n2 * n;
        let n4 = n3 * n;
        let n5 = n4 * n;
        let n6 = n5 * n;

        Self {
            lon0: (f64::from(zone) * 6.0 - 183.0).to_radians(),
            k0a: 0.9996 * a / (1.0 + n) * (1.0 + n2 / 4.0 + n4 / 64.0 + n6 / 256.0),
            e: (2.0 * f - f * f).sqrt(),
            x0: 500_000.0,
            y0: if south { 10_000_000.0 } else { 0.0 },
            alpha: [
                n / 2.0 - 2.0 / 3.0 * n2 + 5.0 / 16.0 * n3 + 41.0 / 180.0 * n4 - 127.0 / 288.0 * n5
                    + 7891.0 / 37800.0 * n6,
                13.0 / 48.0 * n2 - 3.0 / 5.0 * n3 + 557.0 / 1440.0 * n4 + 281.0 / 630.0 * n5
                    - 1_983_433.0 / 1_935_360.0 * n6,
                61.0 / 240.0 * n3 - 103.0 / 140.0 * n4
                    + 15061.0 / 26880.0 * n5
                    + 167_603.0 / 181_440.0 * n6,
                49561.0 / 161_280.0 * n4 - 179.0 / 168.0 * n5 + 6_601_661.0 / 7_257_600.0 * n6,
                34729.0 / 80640.0 * n5 - 3_418_889.0 / 1_995_840.0 * n6,
                212_378_941.0 / 319_334_400.0 * n6,
            ],
            beta: [
                n / 2.0 - 2.0 / 3.0 * n2 + 37.0 / 96.0 * n3 - 1.0 / 360.0 * n4 - 81.0 / 512.0 * n5
                    + 96199.0 / 604_800.0 * n6,
                1.0 / 48.0 * n2 + 1.0 / 15.0 * n3 - 437.0 / 1440.0 * n4 + 46.0 / 105.0 * n5
                    - 1_118_711.0 / 3_870_720.0 * n6,
                17.0 / 480.0 * n3 - 37.0 / 840.0 * n4 - 209.0 / 4480.0 * n5 + 5569.0 / 90720.0 * n6,
                4397.0 / 161_280.0 * n4 - 11.0 / 504.0 * n5 - 830_251.0 / 7_257_600.0 * n6,
                4583.0 / 161_280.0 * n5 - 108_847.0 / 3_991_680.0 * n6,
                20_648_693.0 / 638_668_800.0 * n6,
            ],
        }
    }

    /// (longitude, latitude) en radians → (x, y)
    pub fn forward(&self, lon: f64, lat: f64) -> (f64, f64) {
        let dlon = lon - self.lon0;
        // Tangente de la latitude conforme
        let t = (lat.sin().atanh() - self.e * (self.e * lat.sin()).atanh()).sinh();
        let xi = t.atan2(dlon.cos());
        let eta = (dlon.sin() / (1.0 + t * t).sqrt()).atanh();

        let (mut x, mut y) = (eta, xi);
        for (j, a) in self.alpha.iter().enumerate() {
            let k = 2.0 * (j as f64 + 1.0);
            x += a * (k * xi).cos() * (k * eta).sinh();
            y += a * (k * xi).sin() * (k * eta).cosh();
        }
        (self.x0 + self.k0a * x, self.y0 + self.k0a * y)
    }

    /// (x, y) → (longitude, latitude) en radians
    pub fn inverse(&self, x: f64, y: f64) -> (f64, f64) {
        let xi = (y - self.y0) / self.k0a;
        let eta = (x - self.x0) / self.k0a;

        let (mut xi1, mut eta1) = (xi, eta);
        for (j, b) in self.beta.iter().enumerate() {
            let k = 2.0 * (j as f64 + 1.0);
            xi1 -= b * (k * xi).sin() * (k * eta).cosh();
            eta1 -= b * (k * xi).cos() * (k * eta).sinh();
        }

        // Latitude conforme, puis latitude géodésique par point fixe sur la
        // latitude isométrique (converge en quelques tours)
        let chi = (xi1.sin() / eta1.cosh()).asin();
        let psi = chi.tan().asinh();
        let mut lat = chi;
        for _ in 0..12 {
            let next = (psi + self.e * (self.e * lat.sin()).atanh()).sinh().atan();
            let done = (next - lat).abs() < 1e-15;
            lat = next;
            if done {
                break;
            }
        }
        (self.lon0 + eta1.sinh().atan2(xi1.cos()), lat)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn central_meridian_on_equator() {
        let p = TransverseMercator::utm(20, false, crate::reproject::GRS80);
        let (x, y) = p.forward((-63.0_f64).to_radians(), 0.0);
        assert!((x - 500_000.0).abs() < 1e-6 && y.abs() < 1e-6);

        let south = TransverseMercator::utm(40, true, crate::reproject::GRS80);
        let (x, y) = south.forward(57.0_f64.to_radians(), 0.0);
        assert!((x - 500_000.0).abs() < 1e-6 && (y - 10_000_000.0).abs() < 1e-6);
    }
}
