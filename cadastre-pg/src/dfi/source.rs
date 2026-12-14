//! Découverte du dernier millésime sur data.gouv.fr, téléchargement des
//! archives et inventaire des fichiers départementaux qu'elles contiennent.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context, Result};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tracing::{info, warn};

const DATASET_API: &str =
    "https://www.data.gouv.fr/api/1/datasets/documents-de-filiation-informatises-dfi-des-parcelles/";

const MOIS: [&str; 12] = [
    "janvier",
    "fevrier",
    "mars",
    "avril",
    "mai",
    "juin",
    "juillet",
    "aout",
    "septembre",
    "octobre",
    "novembre",
    "decembre",
];

/// Un millésime trimestriel (« situation octobre 2026 ») et ses archives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Millesime {
    /// Année de situation.
    pub annee: u16,
    /// Mois de situation.
    pub mois: u8,
    /// Archives publiées pour ce millésime.
    pub urls: Vec<String>,
}

impl Millesime {
    /// `AAAA-MM`.
    pub fn label(&self) -> String {
        format!("{:04}-{:02}", self.annee, self.mois)
    }
}

#[derive(Deserialize)]
struct Dataset {
    resources: Vec<Resource>,
}

#[derive(Deserialize)]
struct Resource {
    url: String,
}

/// Client HTTP de data.gouv.fr.
///
/// TLS par rustls avec `ring` et les autorités publiques de `webpki-roots`,
/// comme la connexion PostgreSQL : rien à compiler en C, binaires Windows
/// compris.
pub fn http_client() -> Result<reqwest::Client> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("configuration TLS")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    reqwest::Client::builder()
        .user_agent(concat!("cadastre-pg/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(30))
        // Un flux qui se fige ne doit pas bloquer l'import indéfiniment
        .read_timeout(std::time::Duration::from_secs(60))
        .tls_backend_preconfigured(tls)
        .build()
        .context("client HTTP")
}

/// Liste les millésimes référencés par data.gouv.fr, du plus récent au plus
/// ancien. Les titres et les URL ne suivent aucune convention stable : le
/// millésime est lu dans le motif `situation_<mois>_<année>` de l'URL.
pub async fn discover(client: &reqwest::Client) -> Result<Vec<Millesime>> {
    let dataset: Dataset = client
        .get(DATASET_API)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .context("interrogation de l'API data.gouv.fr")?
        .json()
        .await
        .context("réponse inattendue de l'API data.gouv.fr")?;
    let millesimes = group_by_millesime(dataset.resources.iter().map(|r| r.url.as_str()));
    ensure!(
        !millesimes.is_empty(),
        "aucune archive DFI trouvée sur data.gouv.fr"
    );
    Ok(millesimes)
}

fn group_by_millesime<'a>(urls: impl Iterator<Item = &'a str>) -> Vec<Millesime> {
    let mut map: BTreeMap<(u16, u8), Vec<String>> = BTreeMap::new();
    for url in urls {
        if let Some(key) = millesime_of_url(url) {
            let v = map.entry(key).or_default();
            if !v.iter().any(|u| u == url) {
                v.push(url.to_string());
            }
        }
    }
    map.into_iter()
        .rev()
        .map(|((annee, mois), mut urls)| {
            urls.sort();
            Millesime { annee, mois, urls }
        })
        .collect()
}

/// `…_situation_juillet_20266_dept_50_a_dept_976zip` → (2026, 7).
fn millesime_of_url(url: &str) -> Option<(u16, u8)> {
    let name = url.rsplit('/').next()?.to_ascii_lowercase();
    let rest = &name[name.find("situation_")? + "situation_".len()..];
    let (mois, rest) = rest.split_once('_')?;
    let mois = MOIS.iter().position(|m| *m == mois)? as u8 + 1;
    // Quatre chiffres seulement : une archive a été publiée en « 20266 ».
    let annee: u16 = rest.get(..4)?.parse().ok()?;
    (2015..2100).contains(&annee).then_some((annee, mois))
}

/// Une archive telle que le serveur la décrit au moment de l'import. Deux
/// descriptions identiques désignent le même contenu : un millésime déjà
/// importé est reconnu sans être retéléchargé.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    /// Adresse de l'archive.
    pub url: String,
    /// Taille annoncée (`Content-Length`).
    pub taille: Option<u64>,
    /// En-tête `ETag`.
    pub etag: Option<String>,
    /// En-tête `Last-Modified`.
    pub modifie: Option<String>,
}

/// Les archives publiées sont-elles celles d'un import précédent ? Sans
/// taille annoncée, rien ne permet de l'affirmer.
pub fn same_sources(imported: &[Source], published: &[Source]) -> bool {
    !published.is_empty() && imported == published && published.iter().all(|s| s.taille.is_some())
}

/// Une archive dont le téléchargement est ouvert : les en-têtes sont lus, le
/// contenu ne l'est pas encore.
pub struct Remote {
    /// Description de l'archive par le serveur.
    pub source: Source,
    name: String,
    response: reqwest::Response,
}

/// Ouvre le téléchargement des archives du millésime.
///
/// Une ressource disparue du serveur (404) est ignorée avec un avertissement :
/// data.gouv.fr référence des doublons morts, et le contrôle des départements
/// présents détecte ensuite un vrai manque.
pub async fn open(client: &reqwest::Client, m: &Millesime) -> Result<Vec<Remote>> {
    let tasks = m.urls.iter().map(|url| open_one(client, url));
    let remotes: Vec<Remote> = futures::future::try_join_all(tasks)
        .await?
        .into_iter()
        .flatten()
        .collect();
    ensure!(
        !remotes.is_empty(),
        "aucune archive du millésime {} n'est téléchargeable",
        m.label()
    );
    // Deux archives de même nom s'écriraient dans le même fichier
    for (i, remote) in remotes.iter().enumerate() {
        if let Some(other) = remotes[..i].iter().find(|r| r.name == remote.name) {
            bail!(
                "deux archives portent le même nom local : {} et {}",
                other.source.url,
                remote.source.url
            );
        }
    }
    Ok(remotes)
}

async fn open_one(client: &reqwest::Client, url: &str) -> Result<Option<Remote>> {
    let name: String = url
        .rsplit('/')
        .next()
        .unwrap_or("archive")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();

    let response = client
        .get(url)
        .send()
        .await
        .with_context(|| format!("téléchargement de {url}"))?;
    if matches!(
        response.status(),
        reqwest::StatusCode::NOT_FOUND | reqwest::StatusCode::GONE
    ) {
        warn!(
            "{name} : ressource disparue du serveur ({}), ignorée",
            response.status().as_u16()
        );
        return Ok(None);
    }
    let response = response
        .error_for_status()
        .with_context(|| format!("téléchargement de {url}"))?;
    let header = |name: reqwest::header::HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string)
    };
    let source = Source {
        url: url.to_string(),
        taille: response.content_length(),
        etag: header(reqwest::header::ETAG),
        modifie: header(reqwest::header::LAST_MODIFIED),
    };
    Ok(Some(Remote {
        source,
        name,
        response,
    }))
}

/// Télécharge dans `dir` les archives ouvertes par [`open`] (reprise : un
/// fichier déjà présent avec la bonne taille n'est pas retéléchargé).
pub async fn download(remotes: Vec<Remote>, dir: &Path) -> Result<Vec<PathBuf>> {
    tokio::fs::create_dir_all(dir).await?;
    let tasks = remotes.into_iter().map(|remote| download_one(remote, dir));
    futures::future::try_join_all(tasks).await
}

async fn download_one(remote: Remote, dir: &Path) -> Result<PathBuf> {
    let Remote {
        source,
        name,
        response,
    } = remote;
    let url = source.url.as_str();
    let path = dir.join(&name);
    let expected = source.taille;
    if let (Some(len), Ok(meta)) = (expected, tokio::fs::metadata(&path).await) {
        if meta.len() == len {
            info!("{name} : déjà en cache ({} Mo)", len / 1_000_000);
            return Ok(path);
        }
    }

    let part = dir.join(format!("{name}.part"));
    let mut file = tokio::fs::File::create(&part).await?;
    let mut stream = response.bytes_stream();
    let mut written = 0u64;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("téléchargement de {url}"))?;
        file.write_all(&chunk).await?;
        written += chunk.len() as u64;
    }
    file.flush().await?;
    drop(file);
    if let Some(len) = expected {
        ensure!(written == len, "{name} : {written} octets reçus sur {len}");
    }
    tokio::fs::rename(&part, &path).await?;
    info!("{name} : {} Mo téléchargés", written / 1_000_000);
    Ok(path)
}

/// Emplacement d'un fichier départemental.
#[derive(Debug, Clone)]
pub enum Location {
    /// Entrée d'une archive zip.
    Zip {
        /// Archive zip.
        archive: PathBuf,
        /// Rang de l'entrée dans l'archive.
        index: usize,
    },
    /// Fichier texte extrait d'une archive 7z.
    File(PathBuf),
}

/// Un fichier départemental.
#[derive(Debug, Clone)]
pub struct Member {
    /// Emplacement du fichier.
    pub location: Location,
    /// Nom du fichier dans l'archive.
    pub name: String,
    /// Code département tel qu'il figure dans le nom (`900`, `2A0`, `971`).
    pub dep: String,
    /// Date de situation lue dans le nom du fichier.
    pub annee: u16,
    /// Mois de situation lu dans le nom du fichier.
    pub mois: u8,
    /// Taille décompressée, en octets.
    pub size: u64,
}

const SEVEN_ZIP_MAGIC: &[u8] = b"7z\xbc\xaf\x27\x1c";

/// L'archive est-elle un 7z, quelle que soit son extension ?
pub fn is_seven_zip(path: &Path) -> Result<bool> {
    let mut file = File::open(path).with_context(|| format!("ouverture de {}", path.display()))?;
    let mut magic = [0u8; 6];
    match file.read_exact(&mut magic) {
        Ok(()) => Ok(magic == SEVEN_ZIP_MAGIC),
        // Fichier plus court que la signature
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error).with_context(|| format!("lecture de {}", path.display())),
    }
}

/// Inventorie les fichiers `dfiano-dep<DDD>-<JJMMAAAA>.txt` des archives.
///
/// Le format est reconnu à la signature du fichier, pas à son extension : la
/// DGFiP a publié des 7z nommés `.zip`. Deux dispositions existent :
/// - un zip dont les membres sont les `.txt` (depuis 2026) ;
/// - un 7z contenant un zip par département, chacun contenant un `.txt`
///   (2025). Le 7z est alors extrait dans `work_dir`.
pub fn list_members(archives: &[PathBuf], work_dir: &Path) -> Result<Vec<Member>> {
    let mut members: Vec<Member> = Vec::new();
    for path in archives {
        if is_seven_zip(path)? {
            for inner in extract_seven_zip(path, work_dir)? {
                let is_zip = inner
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("zip"));
                if is_zip {
                    list_zip(&inner, &mut members)?;
                } else {
                    let name = inner
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                    let size = std::fs::metadata(&inner)?.len();
                    push_member(&mut members, Location::File(inner), name, size)?;
                }
            }
        } else {
            list_zip(path, &mut members)?;
        }
    }
    ensure!(
        !members.is_empty(),
        "aucun fichier dfiano-dep*.txt dans les archives"
    );
    Ok(members)
}

fn list_zip(path: &Path, members: &mut Vec<Member>) -> Result<()> {
    let file = File::open(path).with_context(|| format!("ouverture de {}", path.display()))?;
    let mut zip = zip::ZipArchive::new(file)
        .with_context(|| format!("{} n'est ni un zip ni un 7z lisible", path.display()))?;
    for index in 0..zip.len() {
        let entry = zip.by_index(index)?;
        let name = entry.name()?.into_owned();
        let size = entry.size();
        drop(entry);
        push_member(
            members,
            Location::Zip {
                archive: path.to_path_buf(),
                index,
            },
            name,
            size,
        )?;
    }
    Ok(())
}

/// Ajoute le fichier s'il porte un nom de fichier départemental.
fn push_member(
    members: &mut Vec<Member>,
    location: Location,
    name: String,
    size: u64,
) -> Result<()> {
    let Some((dep, annee, mois)) = parse_member_name(&name) else {
        return Ok(());
    };
    if let Some(dup) = members.iter().find(|m| m.dep == dep) {
        bail!(
            "département {dep} présent deux fois ({} et {name})",
            dup.name
        );
    }
    members.push(Member {
        location,
        name,
        dep,
        annee,
        mois,
        size,
    });
    Ok(())
}

/// Extrait les `.zip` et `.txt` d'une archive 7z dans un sous-répertoire de
/// `work_dir` et renvoie leurs chemins. L'extraction est réutilisée d'une
/// exécution à l'autre.
fn extract_seven_zip(path: &Path, work_dir: &Path) -> Result<Vec<PathBuf>> {
    let stem = path.file_name().unwrap_or_default().to_string_lossy();
    let dir = seven_zip_dir(path, work_dir)?;
    let marker = dir.join(".complet");
    if !marker.exists() {
        if dir.exists() {
            std::fs::remove_dir_all(&dir)?;
        }
        std::fs::create_dir_all(&dir)?;
        info!("extraction 7z de {stem}…");
        let mut reader = sevenz_rust2::ArchiveReader::open(path, sevenz_rust2::Password::empty())
            .with_context(|| format!("{} : archive 7z illisible", path.display()))?;
        reader
            .for_each_entries(|entry, data| {
                // Les noms viennent de l'archive : on n'en garde que le
                // dernier composant, et seulement s'il est anodin.
                match (entry.is_directory(), seven_zip_entry_name(entry.name())) {
                    (false, Some(name)) => {
                        let target = dir.join(name);
                        if target.exists() {
                            return Err(
                                std::io::Error::other(format!("{name} présent deux fois")).into()
                            );
                        }
                        std::io::copy(data, &mut File::create(target)?)?;
                    }
                    _ => {
                        std::io::copy(data, &mut std::io::sink())?;
                    }
                }
                Ok(true)
            })
            .with_context(|| format!("{} : extraction 7z", path.display()))?;
        File::create(&marker)?;
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let p = entry?.path();
        if p.file_name().is_some_and(|n| n != ".complet") {
            files.push(p);
        }
    }
    files.sort();
    Ok(files)
}

/// Répertoire d'extraction d'une archive 7z dans `work_dir`.
pub fn seven_zip_dir(path: &Path, work_dir: &Path) -> Result<PathBuf> {
    let stem = path.file_name().unwrap_or_default().to_string_lossy();
    let meta =
        std::fs::metadata(path).with_context(|| format!("ouverture de {}", path.display()))?;
    // La date de modification distingue une archive remplacée par une autre
    // de même nom et de même taille
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs());
    Ok(work_dir.join(format!("{stem}-{}-{modified}", meta.len())))
}

/// Dernier composant d'un nom d'entrée 7z, s'il s'agit d'un `.zip` ou d'un
/// `.txt` au nom sans surprise.
fn seven_zip_entry_name(name: &str) -> Option<&str> {
    let base = name.rsplit(['/', '\\']).next()?;
    let lower = base.to_ascii_lowercase();
    let safe = !base.starts_with('.')
        && base
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    (safe && (lower.ends_with(".zip") || lower.ends_with(".txt"))).then_some(base)
}

/// `dossier/dfiano-dep900-01102026.txt` → ("900", 2026, 10). La casse et le
/// séparateur de répertoires (`/` ou `\`) sont indifférents ; le département
/// est rendu en majuscules (`2A0`).
fn parse_member_name(name: &str) -> Option<(String, u16, u8)> {
    const PREFIX: &str = "dfiano-dep";
    const SUFFIX: &str = ".txt";
    let base = name.rsplit(['/', '\\']).next()?;
    let (prefix, rest) = base.split_at_checked(PREFIX.len())?;
    let (rest, suffix) = rest.split_at_checked(rest.len().checked_sub(SUFFIX.len())?)?;
    if !prefix.eq_ignore_ascii_case(PREFIX) || !suffix.eq_ignore_ascii_case(SUFFIX) {
        return None;
    }
    let (dep, date) = rest.split_once('-')?;
    if dep.len() != 3 || date.len() != 8 || !date.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mois: u8 = date[2..4].parse().ok()?;
    let annee: u16 = date[4..8].parse().ok()?;
    (1..=12)
        .contains(&mois)
        .then(|| (dep.to_ascii_uppercase(), annee, mois))
}

/// Les 101 départements attendus, sous la forme utilisée dans les noms de
/// fichiers.
pub fn expected_deps() -> Vec<String> {
    let mut deps: Vec<String> = (1..=95)
        .filter(|d| *d != 20)
        .map(|d| format!("{d:02}0"))
        .collect();
    deps.extend(["2A0", "2B0", "971", "972", "973", "974", "976"].map(String::from));
    deps
}

/// Départements attendus mais absents des archives (des livraisons partielles
/// ont déjà été publiées).
pub fn missing_deps(members: &[Member]) -> Vec<String> {
    expected_deps()
        .into_iter()
        .filter(|d| !members.iter().any(|m| &m.dep == d))
        .collect()
}

/// Millésime des fichiers : la date de situation la plus récente de leurs noms.
///
/// Les fichiers d'une livraison sont produits sur quelques jours, qui peuvent
/// chevaucher un changement de mois ; les livraisons sont trimestrielles. Un
/// écart de plus d'un mois trahit donc des archives de millésimes différents,
/// dont le mélange donnerait un historique incohérent.
pub fn millesime_of_members(members: &[Member]) -> Result<(u16, u8)> {
    let situation = |m: &Member| (m.annee, m.mois);
    let months = |(annee, mois): (u16, u8)| u32::from(annee) * 12 + u32::from(mois);
    let oldest = members
        .iter()
        .min_by_key(|m| situation(m))
        .ok_or_else(|| anyhow!("aucun fichier"))?;
    let newest = members
        .iter()
        .max_by_key(|m| situation(m))
        .unwrap_or(oldest);
    ensure!(
        months(situation(newest)) - months(situation(oldest)) <= 1,
        "les archives mélangent plusieurs millésimes : {} et {}",
        oldest.name,
        newest.name
    );
    Ok(situation(newest))
}

/// Préallocation maximale à la lecture d'un fichier départemental (les plus
/// gros font une centaine de mégaoctets).
const MAX_PREALLOCATION: u64 = 256 << 20;

/// Lit intégralement un fichier départemental.
pub fn read_member(m: &Member) -> Result<Vec<u8>> {
    let data = match &m.location {
        Location::Zip { archive, index } => {
            let mut zip = zip::ZipArchive::new(File::open(archive)?)?;
            let mut entry = zip.by_index(*index)?;
            // La taille déclarée par l'archive n'est qu'une indication : une
            // valeur aberrante ne doit pas décider d'une allocation
            let mut data = Vec::with_capacity(entry.size().min(MAX_PREALLOCATION) as usize);
            entry.read_to_end(&mut data)?;
            data
        }
        Location::File(path) => std::fs::read(path)?,
    };
    ensure!(
        data.len() as u64 == m.size,
        "{} : taille décompressée inattendue",
        m.name
    );
    Ok(data)
}

/// Empreinte BLAKE3 de l'ensemble des archives (ordre des noms de fichiers).
pub fn fingerprint(archives: &[PathBuf]) -> Result<String> {
    let mut sorted: Vec<&PathBuf> = archives.iter().collect();
    sorted.sort_by_key(|p| p.file_name().map(|n| n.to_os_string()));
    let mut hasher = blake3::Hasher::new();
    for path in sorted {
        let context = || format!("lecture de {}", path.display());
        let mut file = File::open(path).with_context(context)?;
        std::io::copy(&mut file, &mut hasher).with_context(context)?;
    }
    Ok(hasher.finalize().to_hex().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = "https://data.economie.gouv.fr/api/v2/catalog/datasets/x/attachments/";

    #[test]
    fn millesime_lu_dans_l_url() {
        let cas = [
            (
                "documents_de_filiation_informatises_situation_octobre_2026_dept2a_a_dept49zip",
                Some((2026, 10)),
            ),
            (
                "documents_de_filiation_informatises_situation_juillet_20266_dept_50_a_dept_976zip",
                Some((2026, 7)),
            ),
            (
                "documents_de_filiation_informatisee_situation_janvier_2026_dept_2a0_a_dept_550zip",
                Some((2026, 1)),
            ),
            (
                "documents_de_filiation_informatises_situation_avril_2026zip",
                Some((2026, 4)),
            ),
            (
                "documents_de_filiation_informatises_situation_juillet_2025_dept_590_a_dept_976_7z",
                Some((2025, 7)),
            ),
            (
                "documents_de_filiation_informatises_descriptif_du_fichier_janvier2025_pdf",
                None,
            ),
            ("csv?use_labels=true", None),
        ];
        for (nom, attendu) in cas {
            assert_eq!(millesime_of_url(&format!("{BASE}{nom}")), attendu, "{nom}");
        }
    }

    #[test]
    fn regroupement_du_plus_recent_au_plus_ancien() {
        let urls = [
            format!("{BASE}x_situation_juillet_20266_dept_50_a_dept_976zip"),
            format!("{BASE}x_situation_octobre_2026_dept50_a_dept976zip"),
            format!("{BASE}x_situation_juillet_2026_dept2a0_a_dept49zip"),
            format!("{BASE}x_situation_octobre_2026_dept2a_a_dept49zip"),
            format!("{BASE}x_descriptif_du_fichier_pdf"),
        ];
        let m = group_by_millesime(urls.iter().map(String::as_str));
        assert_eq!(m.len(), 2);
        assert_eq!((m[0].label(), m[0].urls.len()), ("2026-10".into(), 2));
        assert_eq!((m[1].label(), m[1].urls.len()), ("2026-07".into(), 2));
        assert!(m[0].urls[0].ends_with("dept2a_a_dept49zip"));
    }

    #[test]
    fn noms_des_fichiers_departementaux() {
        assert_eq!(
            parse_member_name("dfiano-dep900-01102026.txt"),
            Some(("900".into(), 2026, 10))
        );
        assert_eq!(
            parse_member_name("dossier/dfiano-dep2A0-02102026.txt"),
            Some(("2A0".into(), 2026, 10))
        );
        // Zip produit sous Windows, casse quelconque
        assert_eq!(
            parse_member_name("dossier\\DFIANO-DEP2a0-02102026.TXT"),
            Some(("2A0".into(), 2026, 10))
        );
        assert_eq!(parse_member_name("dfiano-dép900-01102026.txt"), None);
        assert_eq!(parse_member_name(".txt"), None);
        assert_eq!(parse_member_name("lisezmoi.txt"), None);
        assert_eq!(parse_member_name("dfiano-dep900-0110202.txt"), None);
    }

    #[test]
    fn noms_des_entrees_7z() {
        assert_eq!(
            seven_zip_entry_name("dfiano-dep590-01072025.zip"),
            Some("dfiano-dep590-01072025.zip")
        );
        assert_eq!(
            seven_zip_entry_name("dossier/sous\\dfiano-dep590-01072025.TXT"),
            Some("dfiano-dep590-01072025.TXT")
        );
        assert_eq!(seven_zip_entry_name("../../etc/passwd"), None);
        assert_eq!(seven_zip_entry_name("..\\..\\x.zip"), Some("x.zip"));
        assert_eq!(seven_zip_entry_name(".cache.zip"), None);
        assert_eq!(seven_zip_entry_name("nom avec espace.zip"), None);
        assert_eq!(seven_zip_entry_name("lisezmoi.pdf"), None);
    }

    fn member(name: &str) -> Member {
        let (dep, annee, mois) = parse_member_name(name).unwrap();
        Member {
            location: Location::File(PathBuf::from(name)),
            name: name.to_string(),
            dep,
            annee,
            mois,
            size: 0,
        }
    }

    #[test]
    fn millesime_des_fichiers() {
        // Une livraison s'étale sur quelques jours, parfois à cheval sur deux mois
        let jours = [
            member("dfiano-dep900-01102026.txt"),
            member("dfiano-dep2A0-02102026.txt"),
        ];
        assert_eq!(millesime_of_members(&jours).unwrap(), (2026, 10));
        let chevauchement = [
            member("dfiano-dep010-31122026.txt"),
            member("dfiano-dep020-01012027.txt"),
        ];
        assert_eq!(millesime_of_members(&chevauchement).unwrap(), (2027, 1));
        // Deux livraisons trimestrielles
        let melange = [
            member("dfiano-dep900-01102026.txt"),
            member("dfiano-dep2A0-01072026.txt"),
        ];
        let error = millesime_of_members(&melange).unwrap_err().to_string();
        assert!(error.contains("plusieurs millésimes"), "{error}");
        assert!(millesime_of_members(&[]).is_err());
    }

    #[test]
    fn archives_deja_importees() {
        let source = |taille| Source {
            url: format!("{BASE}x_situation_octobre_2026zip"),
            taille,
            etag: Some("\"6a590104-ac066cd\"".into()),
            modifie: None,
        };
        let connue = [source(Some(10))];
        assert!(same_sources(&connue, &[source(Some(10))]));
        assert!(!same_sources(&connue, &[source(Some(11))]));
        assert!(!same_sources(&connue, &[]));
        assert!(!same_sources(&[], &[]));
        // Sans taille annoncée, rien n'est affirmé
        assert!(!same_sources(&[source(None)], &[source(None)]));
    }

    #[test]
    fn cent_un_departements() {
        let deps = expected_deps();
        assert_eq!(deps.len(), 101);
        assert!(deps.contains(&"010".to_string()) && deps.contains(&"976".to_string()));
        assert!(!deps.contains(&"200".to_string()));
    }
}
