//! Encodage (E)WKB des géométries, pour PostGIS et pour le calcul d'empreintes

use anyhow::{bail, Result};
use geo::{Coord, Geometry, LineString, Polygon};

const SRID_FLAG: u32 = 0x2000_0000;

/// Écrit `geometry` en WKB petit-boutiste. Avec `srid`, produit de l'EWKB PostGIS.
pub fn write(geometry: &Geometry, srid: Option<u32>, out: &mut Vec<u8>) -> Result<()> {
    match geometry {
        Geometry::Point(p) => {
            header(1, srid, out);
            coord(&p.0, out);
        }
        Geometry::LineString(l) => {
            header(2, srid, out);
            coords(&l.0, out);
        }
        Geometry::Polygon(p) => {
            header(3, srid, out);
            polygon_body(p, out);
        }
        Geometry::MultiPoint(mp) => {
            header(4, srid, out);
            count(mp.0.len(), out);
            for p in &mp.0 {
                header(1, None, out);
                coord(&p.0, out);
            }
        }
        Geometry::MultiLineString(ml) => {
            header(5, srid, out);
            count(ml.0.len(), out);
            for l in &ml.0 {
                header(2, None, out);
                coords(&l.0, out);
            }
        }
        Geometry::MultiPolygon(mp) => {
            header(6, srid, out);
            count(mp.0.len(), out);
            for p in &mp.0 {
                header(3, None, out);
                polygon_body(p, out);
            }
        }
        Geometry::GeometryCollection(gc) => {
            header(7, srid, out);
            count(gc.0.len(), out);
            for g in &gc.0 {
                write(g, None, out)?;
            }
        }
        other => bail!("type de géométrie non pris en charge : {other:?}"),
    }
    Ok(())
}

fn header(kind: u32, srid: Option<u32>, out: &mut Vec<u8>) {
    out.push(1); // petit-boutiste
    match srid {
        Some(srid) => {
            out.extend_from_slice(&(kind | SRID_FLAG).to_le_bytes());
            out.extend_from_slice(&srid.to_le_bytes());
        }
        None => out.extend_from_slice(&kind.to_le_bytes()),
    }
}

fn count(n: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(&(n as u32).to_le_bytes());
}

fn coord(c: &Coord, out: &mut Vec<u8>) {
    out.extend_from_slice(&c.x.to_le_bytes());
    out.extend_from_slice(&c.y.to_le_bytes());
}

fn coords(cs: &[Coord], out: &mut Vec<u8>) {
    count(cs.len(), out);
    for c in cs {
        coord(c, out);
    }
}

fn ring(r: &LineString, out: &mut Vec<u8>) {
    coords(&r.0, out);
}

fn polygon_body(p: &Polygon, out: &mut Vec<u8>) {
    // Polygone vide : aucun anneau, et non un anneau sans point
    if p.exterior().0.is_empty() && p.interiors().is_empty() {
        count(0, out);
        return;
    }
    count(1 + p.interiors().len(), out);
    ring(p.exterior(), out);
    for interior in p.interiors() {
        ring(interior, out);
    }
}

/// Ajoute la représentation hexadécimale de `bytes` à `out`
pub fn push_hex(bytes: &[u8], out: &mut Vec<u8>) {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    out.reserve(bytes.len() * 2);
    for b in bytes {
        out.push(DIGITS[usize::from(b >> 4)]);
        out.push(DIGITS[usize::from(b & 0x0f)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use geo::{point, polygon};

    fn hex(geometry: &Geometry, srid: Option<u32>) -> String {
        let mut wkb = Vec::new();
        write(geometry, srid, &mut wkb).unwrap();
        let mut out = Vec::new();
        push_hex(&wkb, &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn point_matches_postgis_output() {
        // SELECT encode(ST_AsEWKB(ST_SetSRID(ST_MakePoint(1, 2), 4326)), 'hex')
        let p: Geometry = point!(x: 1.0, y: 2.0).into();
        assert_eq!(
            hex(&p, Some(4326)),
            "0101000020e6100000000000000000f03f0000000000000040"
        );
        assert_eq!(hex(&p, None), "0101000000000000000000f03f0000000000000040");
    }

    #[test]
    fn empty_polygon_has_no_ring() {
        // SELECT encode(ST_AsEWKB('SRID=2154;POLYGON EMPTY'::geometry), 'hex')
        let empty: Geometry = geo::Polygon::new(geo::LineString::new(vec![]), vec![]).into();
        let mut out = Vec::new();
        write(&empty, Some(2154), &mut out).unwrap();
        let mut hex = Vec::new();
        push_hex(&out, &mut hex);
        assert_eq!(
            String::from_utf8(hex).unwrap(),
            "01030000206a08000000000000"
        );
    }

    #[test]
    fn polygon_with_hole_layout() {
        let p: Geometry = polygon!(
            exterior: [(x: 0., y: 0.), (x: 4., y: 0.), (x: 4., y: 4.), (x: 0., y: 0.)],
            interiors: [[(x: 1., y: 0.5), (x: 3., y: 2.), (x: 3., y: 1.), (x: 1., y: 0.5)]],
        )
        .into();
        let mut wkb = Vec::new();
        write(&p, None, &mut wkb).unwrap();
        // en-tête (5) + nb anneaux (4) + 2 × (nb points (4) + 4 × 16)
        assert_eq!(wkb.len(), 5 + 4 + 2 * (4 + 64));
        assert_eq!(&wkb[..9], &[1, 3, 0, 0, 0, 2, 0, 0, 0]);
    }
}
