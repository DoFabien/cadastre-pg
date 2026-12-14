//! Lecture d'un fichier DFI départemental (`dfiano-depDDD-JJMMAAAA.txt`) et
//! encodage direct au format `COPY ... (FORMAT binary)` de PostgreSQL.
//!
//! Format (descriptif DGFiP de janvier 2025, vérifié sur le millésime
//! d'octobre 2026) : ASCII, CRLF, champs de taille fixe séparés par `;`,
//! sans en-tête. Chaque lot d'analyse occupe deux lignes successives :
//! type 1 (parcelles mères) puis type 2 (parcelles filles).
//!
//! ```text
//! 900;001;000;0000150;1;19890807;XXXXXREDACTEURDUDOCUMENTXXXXXX;XNUMX;00001;1; D0095;
//! 0   4   8   12      20 22      31                             62    68    74 76…
//! ```

use anyhow::{bail, ensure, Result};

use crate::date::Date;

/// Longueur de l'en-tête fixe, `;` final compris. Les cellules suivent.
const HEADER_LEN: usize = 76;
/// Une cellule parcelle : section (2) + numéro de plan (4) + `;`.
const CELL_LEN: usize = 7;
/// Positions des `;` dans l'en-tête.
const SEPARATORS: [usize; 10] = [3, 7, 11, 19, 21, 30, 61, 67, 73, 75];
/// Position du type de ligne (`1` = mères, `2` = filles).
const TYPE_POS: usize = 74;

/// Signature du format binaire de COPY, suivie des drapeaux (0) et de la
/// longueur de l'extension d'en-tête (0).
const PGCOPY_HEADER: &[u8] = b"PGCOPY\n\xff\r\n\0\0\0\0\0\0\0\0\0";

/// Identifiant parcellaire sur 14 caractères : INSEE (5) + préfixe (3) +
/// section (2) + numéro (4).
type Idu = [u8; 14];

/// Compteurs d'un fichier ou d'un import.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Lignes lues (deux par lot).
    pub lignes: u64,
    /// Lots d'analyse (lignes de `mouvement`).
    pub mouvements: u64,
    /// Liens mère → fille (lignes de `filiation`).
    pub filiations: u64,
    /// Lots sans parcelle mère (extraction du domaine non cadastré).
    pub sans_mere: u64,
    /// Lots sans parcelle fille (passage au domaine public).
    pub sans_fille: u64,
    /// Lots sans mère ni fille : présents dans `mouvement`, absents de `filiation`.
    pub vides: u64,
    /// Plus grand nombre de parcelles sur une ligne.
    pub max_cellules: u16,
    /// Dates de validation extrêmes, en jours depuis le 2000-01-01.
    pub date_min: Option<i32>,
    /// Voir `date_min`.
    pub date_max: Option<i32>,
}

impl Stats {
    /// Ajoute les compteurs d'un autre fichier.
    pub fn merge(&mut self, o: &Stats) {
        self.lignes += o.lignes;
        self.mouvements += o.mouvements;
        self.filiations += o.filiations;
        self.sans_mere += o.sans_mere;
        self.sans_fille += o.sans_fille;
        self.vides += o.vides;
        self.max_cellules = self.max_cellules.max(o.max_cellules);
        self.date_min = match (self.date_min, o.date_min) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        self.date_max = match (self.date_max, o.date_max) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
    }
}

/// Résultat du parsing d'un fichier : deux flux COPY binaires complets
/// (en-tête et fin de flux compris).
pub struct Batch {
    /// Flux COPY de la table `mouvement`.
    pub mouvements: Vec<u8>,
    /// Flux COPY de la table `filiation`.
    pub filiations: Vec<u8>,
    /// Compteurs du fichier.
    pub stats: Stats,
}

/// Nombre de lignes non vides du fichier (une fin de fichier sans saut de
/// ligne final compte pour une ligne).
pub fn count_lines(data: &[u8]) -> usize {
    lines(data).count()
}

fn lines(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .filter(|l| !l.is_empty())
}

/// Parse le fichier du département `dep` (`900`, `2A0`, `971`). Les mouvements
/// reçoivent les identifiants `first_id`, `first_id + 1`, … dans l'ordre du
/// fichier.
///
/// Chaque ligne doit porter le département du fichier : le contrôle des
/// départements présents repose sur les noms de fichiers.
pub fn parse_file(data: &[u8], dep: &str, first_id: i32) -> Result<Batch> {
    let mut mouvements = Vec::with_capacity(data.len() / 3);
    let mut filiations = Vec::with_capacity(data.len() / 2);
    mouvements.extend_from_slice(PGCOPY_HEADER);
    filiations.extend_from_slice(PGCOPY_HEADER);

    let mut stats = Stats::default();
    let mut meres: Vec<Idu> = Vec::with_capacity(176);
    let mut filles: Vec<Idu> = Vec::with_capacity(176);
    let mut next_id = Some(first_id);
    let mut it = lines(data);
    let mut no = 0u64;

    while let Some(l1) = it.next() {
        no += 1;
        let Some(l2) = it.next() else {
            bail!("ligne {no} : ligne de type 1 sans ligne de type 2 (fin de fichier)");
        };
        let id =
            next_id.ok_or_else(|| anyhow::anyhow!("dépassement de l'identifiant de mouvement"))?;
        let h = parse_header(l1).map_err(|e| e.context(format!("ligne {no}")))?;
        parse_header(l2).map_err(|e| e.context(format!("ligne {}", no + 1)))?;
        ensure!(
            l1[TYPE_POS] == b'1' && l2[TYPE_POS] == b'2',
            "ligne {no} : types de ligne « {}{} » au lieu de « 12 »",
            l1[TYPE_POS] as char,
            l2[TYPE_POS] as char
        );
        ensure!(
            l1[..TYPE_POS] == l2[..TYPE_POS],
            "ligne {no} : les lignes mères et filles ne décrivent pas le même lot"
        );
        ensure!(
            l1[..3].eq_ignore_ascii_case(dep.as_bytes()),
            "ligne {no} : département {} dans le fichier du département {dep}",
            String::from_utf8_lossy(&l1[..3])
        );
        parse_cells(l1, &h, &mut meres).map_err(|e| e.context(format!("ligne {no}")))?;
        parse_cells(l2, &h, &mut filles).map_err(|e| e.context(format!("ligne {}", no + 1)))?;
        no += 1;

        // dfi.mouvement
        put_i16(&mut mouvements, 9);
        put_i32_field(&mut mouvements, id);
        put_bytes_field(&mut mouvements, &h.idu_prefix[..5]);
        put_bytes_field(&mut mouvements, &h.idu_prefix[5..8]);
        put_i32_field(&mut mouvements, h.dfi_num);
        put_i32_field(&mut mouvements, h.lot_num);
        put_i32_field(&mut mouvements, h.date);
        put_i16_field(&mut mouvements, h.nature);
        let (nb_meres, nb_filles) = match (i16::try_from(meres.len()), i16::try_from(filles.len()))
        {
            (Ok(nb_meres), Ok(nb_filles)) => (nb_meres, nb_filles),
            _ => bail!("ligne {no} : trop de parcelles dans le lot"),
        };
        put_i16_field(&mut mouvements, nb_meres);
        put_i16_field(&mut mouvements, nb_filles);

        // dfi.filiation : produit mères × filles, NULL pour un côté vide.
        match (meres.is_empty(), filles.is_empty()) {
            (true, true) => stats.vides += 1,
            (true, false) => {
                stats.sans_mere += 1;
                for f in &filles {
                    put_edge(&mut filiations, None, Some(f), id);
                }
                stats.filiations += filles.len() as u64;
            }
            (false, true) => {
                stats.sans_fille += 1;
                for m in &meres {
                    put_edge(&mut filiations, Some(m), None, id);
                }
                stats.filiations += meres.len() as u64;
            }
            (false, false) => {
                for m in &meres {
                    for f in &filles {
                        put_edge(&mut filiations, Some(m), Some(f), id);
                    }
                }
                stats.filiations += meres.len() as u64 * filles.len() as u64;
            }
        }

        stats.mouvements += 1;
        stats.max_cellules = stats.max_cellules.max(nb_meres.max(nb_filles) as u16);
        stats.date_min = Some(stats.date_min.map_or(h.date, |d| d.min(h.date)));
        stats.date_max = Some(stats.date_max.map_or(h.date, |d| d.max(h.date)));
        next_id = id.checked_add(1);
    }
    stats.lignes = no;

    put_i16(&mut mouvements, -1);
    put_i16(&mut filiations, -1);
    Ok(Batch {
        mouvements,
        filiations,
        stats,
    })
}

struct Header {
    /// INSEE (5) + préfixe de section (3) : les 8 premiers caractères de l'IDU.
    idu_prefix: [u8; 8],
    dfi_num: i32,
    lot_num: i32,
    nature: i16,
    /// Jours depuis le 2000-01-01 (représentation binaire du type `date`).
    date: i32,
}

fn parse_header(l: &[u8]) -> Result<Header> {
    ensure!(
        l.len() >= HEADER_LEN && (l.len() - HEADER_LEN).is_multiple_of(CELL_LEN),
        "longueur de ligne inattendue ({} caractères)",
        l.len()
    );
    ensure!(
        SEPARATORS.iter().all(|&p| l[p] == b';'),
        "séparateurs absents des positions attendues : le format du fichier a changé ?"
    );
    let dep = &l[0..3];
    let commune = &l[4..7];
    let prefixe = &l[8..11];
    ensure!(
        dep.iter()
            .chain(commune)
            .chain(prefixe)
            .all(|c| c.is_ascii_digit() || c.is_ascii_uppercase()),
        "code département, commune ou préfixe invalide"
    );
    // Le code département est sur 2 caractères + un 3e : « 0 » en métropole
    // (900, 2A0) ; dans les DOM, c'est aussi le 1er chiffre du code commune
    // (971 + 101 → INSEE 97101).
    if &dep[..2] == b"97" {
        ensure!(
            dep[2] == commune[0],
            "code commune DOM incohérent avec le département"
        );
    } else {
        ensure!(dep[2] == b'0', "code département inattendu");
    }
    let mut idu_prefix = [0u8; 8];
    idu_prefix[..2].copy_from_slice(&dep[..2]);
    idu_prefix[2..5].copy_from_slice(commune);
    idu_prefix[5..8].copy_from_slice(prefixe);

    let nature = digits(&l[20..21])? as i16;
    let d = &l[22..30];
    Ok(Header {
        idu_prefix,
        dfi_num: digits(&l[12..19])?,
        lot_num: digits(&l[68..73])?,
        nature,
        date: pg_date(digits(&d[0..4])?, digits(&d[4..6])?, digits(&d[6..8])?)?,
    })
}

fn parse_cells(l: &[u8], h: &Header, out: &mut Vec<Idu>) -> Result<()> {
    out.clear();
    // La longueur de la ligne est un multiple exact des cellules (parse_header)
    let (cells, _) = l[HEADER_LEN..].as_chunks::<CELL_LEN>();
    for cell in cells {
        ensure!(cell[6] == b';', "cellule parcelle mal délimitée");
        let mut idu = [0u8; 14];
        idu[..8].copy_from_slice(&h.idu_prefix);
        for (i, &c) in cell[..6].iter().enumerate() {
            idu[8 + i] = match c {
                // Une section à une lettre est complétée à gauche par un
                // espace dans le fichier, par un zéro dans l'IDU.
                b' ' if i < 2 => b'0',
                b'A'..=b'Z' | b'0'..=b'9' if i < 2 => c,
                b'0'..=b'9' => c,
                _ => bail!(
                    "référence de parcelle invalide « {} »",
                    String::from_utf8_lossy(&cell[..6])
                ),
            };
        }
        out.push(idu);
    }
    Ok(())
}

fn digits(s: &[u8]) -> Result<i32> {
    let mut n = 0i32;
    for &c in s {
        ensure!(
            c.is_ascii_digit(),
            "champ numérique invalide « {} »",
            String::from_utf8_lossy(s)
        );
        n = n * 10 + (c - b'0') as i32;
    }
    Ok(n)
}

/// Date civile → jours depuis le 2000-01-01 (algorithme `days_from_civil`).
///
/// Une date absente du calendrier (30 février) est refusée : le format binaire
/// de COPY transporte un nombre de jours, que PostgreSQL ne peut pas contrôler.
fn pg_date(y: i32, m: i32, d: i32) -> Result<i32> {
    let in_calendar = match (u16::try_from(y), u8::try_from(m), u8::try_from(d)) {
        (Ok(y), Ok(m), Ok(d)) => Date::new(y, m, d).is_some(),
        _ => false,
    };
    ensure!(
        (1800..=2200).contains(&y) && in_calendar,
        "date de validation invalide {y:04}-{m:02}-{d:02}"
    );
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    // 730 425 jours entre 0000-03-01 et 2000-01-01.
    Ok(era * 146_097 + doe - 730_425)
}

/// Jours depuis le 2000-01-01 → `AAAA-MM-JJ` (pour les journaux).
pub fn format_pg_date(days: i32) -> String {
    let z = days + 730_425;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}-{m:02}-{d:02}")
}

fn put_i16(buf: &mut Vec<u8>, v: i16) {
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_i16_field(buf: &mut Vec<u8>, v: i16) {
    buf.extend_from_slice(&2i32.to_be_bytes());
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_i32_field(buf: &mut Vec<u8>, v: i32) {
    buf.extend_from_slice(&4i32.to_be_bytes());
    buf.extend_from_slice(&v.to_be_bytes());
}

fn put_bytes_field(buf: &mut Vec<u8>, v: &[u8]) {
    buf.extend_from_slice(&(v.len() as i32).to_be_bytes());
    buf.extend_from_slice(v);
}

fn put_opt_field(buf: &mut Vec<u8>, v: Option<&Idu>) {
    match v {
        Some(v) => put_bytes_field(buf, v),
        None => buf.extend_from_slice(&(-1i32).to_be_bytes()),
    }
}

fn put_edge(buf: &mut Vec<u8>, mere: Option<&Idu>, fille: Option<&Idu>, mouvement_id: i32) {
    put_i16(buf, 3);
    put_opt_field(buf, mere);
    put_opt_field(buf, fille);
    put_i32_field(buf, mouvement_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: &str = "XXXXXREDACTEURDUDOCUMENTXXXXXX;XNUMX";

    fn file(lines: &[String]) -> Vec<u8> {
        lines
            .iter()
            .flat_map(|l| format!("{l}\r\n").into_bytes())
            .collect()
    }

    fn line(
        loc: &str,
        dfi: &str,
        nature: u8,
        date: &str,
        lot: &str,
        typ: u8,
        cells: &[&str],
    ) -> String {
        let cells: String = cells.iter().map(|c| format!("{c};")).collect();
        format!("{loc};{dfi};{nature};{date};{H};{lot};{typ};{cells}")
    }

    /// Décode un flux COPY binaire en lignes de champs (None = NULL).
    fn decode(buf: &[u8]) -> Vec<Vec<Option<Vec<u8>>>> {
        assert_eq!(&buf[..PGCOPY_HEADER.len()], PGCOPY_HEADER);
        let mut p = PGCOPY_HEADER.len();
        let mut rows = Vec::new();
        loop {
            let n = i16::from_be_bytes(buf[p..p + 2].try_into().unwrap());
            p += 2;
            if n == -1 {
                assert_eq!(p, buf.len());
                return rows;
            }
            let mut row = Vec::new();
            for _ in 0..n {
                let len = i32::from_be_bytes(buf[p..p + 4].try_into().unwrap());
                p += 4;
                if len < 0 {
                    row.push(None);
                } else {
                    row.push(Some(buf[p..p + len as usize].to_vec()));
                    p += len as usize;
                }
            }
            rows.push(row);
        }
    }

    fn text(f: &Option<Vec<u8>>) -> Option<String> {
        f.as_ref().map(|b| String::from_utf8(b.clone()).unwrap())
    }

    fn int(f: &Option<Vec<u8>>) -> i32 {
        let b = f.as_ref().unwrap();
        match b.len() {
            2 => i16::from_be_bytes(b[..].try_into().unwrap()) as i32,
            4 => i32::from_be_bytes(b[..].try_into().unwrap()),
            n => panic!("entier de {n} octets"),
        }
    }

    #[test]
    fn ligne_reelle_du_territoire_de_belfort() {
        let data = b"900;001;000;0000150;1;19890807;XXXXXREDACTEURDUDOCUMENTXXXXXX;XNUMX;00001;1; D0095;\r\n\
                     900;001;000;0000150;1;19890807;XXXXXREDACTEURDUDOCUMENTXXXXXX;XNUMX;00001;2; D0212; D0213;\r\n";
        let b = parse_file(data, "900", 42).unwrap();
        assert_eq!(b.stats.lignes, 2);
        assert_eq!(b.stats.mouvements, 1);
        assert_eq!(b.stats.filiations, 2);

        let m = decode(&b.mouvements);
        assert_eq!(m.len(), 1);
        assert_eq!(int(&m[0][0]), 42);
        assert_eq!(text(&m[0][1]).unwrap(), "90001");
        assert_eq!(text(&m[0][2]).unwrap(), "000");
        assert_eq!(int(&m[0][3]), 150);
        assert_eq!(int(&m[0][4]), 1);
        assert_eq!(format_pg_date(int(&m[0][5])), "1989-08-07");
        assert_eq!(int(&m[0][6]), 1);
        assert_eq!(int(&m[0][7]), 1);
        assert_eq!(int(&m[0][8]), 2);

        let f = decode(&b.filiations);
        assert_eq!(f.len(), 2);
        assert_eq!(text(&f[0][0]).unwrap(), "900010000D0095");
        assert_eq!(text(&f[0][1]).unwrap(), "900010000D0212");
        assert_eq!(text(&f[1][1]).unwrap(), "900010000D0213");
        assert_eq!(int(&f[1][2]), 42);
    }

    #[test]
    fn identifiants_corse_dom_marseille_alsace() {
        let cas = [
            ("2A0;249;000", "AB0012", "2A249000AB0012"),
            ("971;101;000", "AD1382", "97101000AD1382"),
            ("130;201;801", " A0017", "132018010A0017"),
            ("670;482;000", "050134", "67482000050134"),
            ("900;068;073", "ZA0250", "90068073ZA0250"),
        ];
        for (loc, cell, attendu) in cas {
            let data = file(&[
                line(loc, "0000001", 1, "20200102", "00001", 1, &[cell]),
                line(loc, "0000001", 1, "20200102", "00001", 2, &[]),
            ]);
            let f = decode(&parse_file(&data, &loc[..3], 1).unwrap().filiations);
            assert_eq!(text(&f[0][0]).unwrap(), attendu);
        }
    }

    #[test]
    fn cotes_vides_et_produit_cartesien() {
        let loc = "900;001;000";
        let data = file(&[
            // 2 mères × 3 filles
            line(
                loc,
                "0000001",
                4,
                "20200102",
                "00001",
                1,
                &["AA0001", "AA0002"],
            ),
            line(
                loc,
                "0000001",
                4,
                "20200102",
                "00001",
                2,
                &["AB0001", "AB0002", "AB0003"],
            ),
            // sans mère : extraction du domaine non cadastré
            line(loc, "0000001", 4, "20200102", "00002", 1, &[]),
            line(loc, "0000001", 4, "20200102", "00002", 2, &["AB0004"]),
            // sans fille : passage au domaine public
            line(loc, "0000002", 1, "20210304", "00001", 1, &["AA0003"]),
            line(loc, "0000002", 1, "20210304", "00001", 2, &[]),
            // ni mère ni fille
            line(loc, "0000003", 1, "20210305", "00001", 1, &[]),
            line(loc, "0000003", 1, "20210305", "00001", 2, &[]),
        ]);
        assert_eq!(count_lines(&data), 8);
        let b = parse_file(&data, "900", 10).unwrap();
        assert_eq!(
            (
                b.stats.mouvements,
                b.stats.filiations,
                b.stats.sans_mere,
                b.stats.sans_fille,
                b.stats.vides
            ),
            (4, 8, 1, 1, 1)
        );
        assert_eq!(b.stats.max_cellules, 3);
        assert_eq!(format_pg_date(b.stats.date_min.unwrap()), "2020-01-02");
        assert_eq!(format_pg_date(b.stats.date_max.unwrap()), "2021-03-05");

        let m = decode(&b.mouvements);
        assert_eq!(
            m.iter().map(|r| int(&r[0])).collect::<Vec<_>>(),
            [10, 11, 12, 13]
        );
        assert_eq!((int(&m[3][7]), int(&m[3][8])), (0, 0));

        let f = decode(&b.filiations);
        assert_eq!(f.len(), 8);
        assert_eq!(f.iter().filter(|r| int(&r[2]) == 10).count(), 6);
        let sans_mere = f.iter().find(|r| int(&r[2]) == 11).unwrap();
        assert_eq!(
            (text(&sans_mere[0]), text(&sans_mere[1])),
            (None, Some("90001000AB0004".into()))
        );
        let sans_fille = f.iter().find(|r| int(&r[2]) == 12).unwrap();
        assert_eq!(
            (text(&sans_fille[0]), text(&sans_fille[1])),
            (Some("90001000AA0003".into()), None)
        );
    }

    #[test]
    fn fichier_sans_saut_de_ligne_final() {
        let mut data = file(&[
            line(
                "900;001;000",
                "0000001",
                1,
                "20200102",
                "00001",
                1,
                &["AA0001"],
            ),
            line(
                "900;001;000",
                "0000001",
                1,
                "20200102",
                "00001",
                2,
                &["AA0002"],
            ),
        ]);
        data.truncate(data.len() - 2);
        assert_eq!(count_lines(&data), 2);
        assert_eq!(parse_file(&data, "900", 1).unwrap().stats.mouvements, 1);
    }

    #[test]
    fn anomalies_rejetees() {
        let loc = "900;001;000";
        let ok1 = line(loc, "0000001", 1, "20200102", "00001", 1, &["AA0001"]);
        let ok2 = line(loc, "0000001", 1, "20200102", "00001", 2, &["AA0002"]);
        let err_in = |dep: &str, lines: &[String]| {
            parse_file(&file(lines), dep, 1)
                .err()
                .map(|e| format!("{e:#}"))
        };
        let err = |lines: &[String]| err_in("900", lines);

        assert!(err(&[ok1.clone(), ok2.clone()]).is_none());
        // ligne mère orpheline
        assert!(err(std::slice::from_ref(&ok1))
            .unwrap()
            .contains("sans ligne de type 2"));
        // deux lignes de type 1
        assert!(err(&[ok1.clone(), ok1.clone()])
            .unwrap()
            .contains("types de ligne"));
        // lots différents
        let autre = line(loc, "0000001", 1, "20200102", "00002", 2, &["AA0002"]);
        assert!(err(&[ok1.clone(), autre]).unwrap().contains("même lot"));
        // date impossible
        let d1 = line(loc, "0000001", 1, "20201302", "00001", 1, &[]);
        let d2 = line(loc, "0000001", 1, "20201302", "00001", 2, &[]);
        assert!(err(&[d1, d2]).unwrap().contains("date de validation"));
        // cellule invalide
        let c1 = line(loc, "0000001", 1, "20200102", "00001", 1, &["aa0001"]);
        assert!(err(&[c1, ok2.clone()])
            .unwrap()
            .contains("référence de parcelle"));
        // ancien format (sans numéro de géomètre) : séparateurs décalés
        let ancien = ok1.replace(";XNUMX", "");
        assert!(err(&[ancien.clone(), ancien]).is_some());
        // DOM : 3e chiffre du département ≠ 1er chiffre de la commune
        let dom1 = line("971;201;000", "0000001", 1, "20200102", "00001", 1, &[]);
        let dom2 = line("971;201;000", "0000001", 1, "20200102", "00001", 2, &[]);
        assert!(err_in("971", &[dom1, dom2]).unwrap().contains("DOM"));
        // lignes d'un autre département que celui du fichier
        assert!(err_in("250", &[ok1.clone(), ok2.clone()])
            .unwrap()
            .contains("dans le fichier du département 250"));
        // code en minuscules
        let min1 = line("2a0;249;000", "0000001", 1, "20200102", "00001", 1, &[]);
        let min2 = line("2a0;249;000", "0000001", 1, "20200102", "00001", 2, &[]);
        assert!(err_in("2A0", &[min1, min2]).unwrap().contains("invalide"));
        // dernier identifiant disponible : accepté, le suivant ne l'est plus
        let last = file(&[ok1.clone(), ok2.clone()]);
        assert!(parse_file(&last, "900", i32::MAX).is_ok());
        let two = file(&[ok1.clone(), ok2.clone(), ok1.clone(), ok2.clone()]);
        assert!(parse_file(&two, "900", i32::MAX).is_err());
    }

    #[test]
    fn dates() {
        assert_eq!(pg_date(2000, 1, 1).unwrap(), 0);
        assert_eq!(pg_date(2000, 3, 1).unwrap(), 60);
        assert_eq!(pg_date(1999, 12, 31).unwrap(), -1);
        assert_eq!(pg_date(1985, 7, 26).unwrap(), -5272);
        // Dates absentes du calendrier : refusées, pas décalées au mois suivant
        assert_eq!(
            pg_date(2024, 2, 29).unwrap(),
            pg_date(2024, 3, 1).unwrap() - 1
        );
        for (y, m, d) in [
            (2020, 2, 30),
            (2023, 2, 29),
            (2021, 4, 31),
            (2020, 0, 1),
            (2020, 1, 0),
        ] {
            assert!(pg_date(y, m, d).is_err(), "{y}-{m}-{d}");
        }
        for d in [-5272, -1, 0, 59, 60, 9770, 9861] {
            let s = format_pg_date(d);
            let (y, m, j) = (
                s[0..4].parse().unwrap(),
                s[5..7].parse().unwrap(),
                s[8..10].parse().unwrap(),
            );
            assert_eq!(pg_date(y, m, j).unwrap(), d, "{s}");
        }
    }
}
