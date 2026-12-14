//! Connexion à PostgreSQL

pub mod merge;
pub mod schema;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres::Client;

/// Mode de chiffrement de la connexion
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SslMode {
    /// Connexion en clair
    Disable,
    /// TLS si le serveur le propose, sinon en clair
    Prefer,
    /// TLS obligatoire, certificat du serveur vérifié
    Require,
}

impl SslMode {
    /// Analyse une valeur de `--ssl` / `PGSSLMODE`
    pub fn parse(value: &str) -> Result<Self> {
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "disable" => Self::Disable,
            "allow" | "prefer" => Self::Prefer,
            "require" | "verify-ca" | "verify-full" => Self::Require,
            other => bail!("mode SSL « {other} » inconnu (attendu : disable, prefer ou require)"),
        })
    }
}

/// Paramètres de connexion
#[derive(Debug, Clone)]
pub struct DbConfig {
    /// Hôte ou chemin de socket Unix
    pub host: String,
    /// Port
    pub port: u16,
    /// Base de données
    pub dbname: String,
    /// Utilisateur
    pub user: String,
    /// Mot de passe
    pub password: Option<String>,
    /// Chiffrement
    pub ssl: SslMode,
    /// Autorité de certification supplémentaire (fichier PEM), en plus des
    /// autorités publiques
    pub ssl_root_cert: Option<PathBuf>,
}

impl DbConfig {
    /// Paramètres lus dans les variables d'environnement `PG*` standard
    pub fn from_env() -> Result<Self> {
        let var = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        Ok(Self {
            host: var("PGHOST").unwrap_or_else(|| "localhost".into()),
            port: match var("PGPORT") {
                Some(port) => port
                    .parse()
                    .with_context(|| format!("PGPORT « {port} » invalide"))?,
                None => 5432,
            },
            dbname: var("PGDATABASE").unwrap_or_else(|| "cadastre".into()),
            user: var("PGUSER").unwrap_or_else(|| "postgres".into()),
            password: var("PGPASSWORD"),
            ssl: match var("PGSSLMODE") {
                Some(mode) => SslMode::parse(&mode).context("PGSSLMODE")?,
                None => SslMode::Disable,
            },
            ssl_root_cert: var("PGSSLROOTCERT").map(PathBuf::from),
        })
    }

    fn tls_config(&self) -> Result<rustls::ClientConfig> {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::CertificateDer;

        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        if let Some(path) = &self.ssl_root_cert {
            let context = || format!("certificat racine {}", path.display());
            let mut added = 0;
            for cert in CertificateDer::pem_file_iter(path).with_context(context)? {
                roots
                    .add(cert.with_context(context)?)
                    .with_context(context)?;
                added += 1;
            }
            if added == 0 {
                bail!("{} : aucun certificat PEM trouvé", context());
            }
        }

        // `ring` se compile partout sans outillage C particulier (binaires
        // Windows compris). rustls le signale obsolète faute d'algorithmes
        // post-quantiques, que les serveurs PostgreSQL ne négocient pas encore.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Ok(rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("configuration TLS")?
            .with_root_certificates(roots)
            .with_no_client_auth())
    }

    /// Ouvre une connexion
    pub async fn connect(&self) -> Result<Client> {
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.host)
            .port(self.port)
            .dbname(&self.dbname)
            .user(&self.user)
            .application_name("cadastre-pg")
            // Une connexion reste inactive pendant un téléchargement ou une
            // construction d'index : sans signe de vie, un pare-feu la coupe
            .keepalives_idle(std::time::Duration::from_secs(60));
        if let Some(password) = &self.password {
            config.password(password);
        }
        let target = || {
            format!(
                "connexion à PostgreSQL impossible ({}@{}:{}/{})",
                self.user, self.host, self.port, self.dbname
            )
        };

        match self.ssl {
            SslMode::Disable => {
                config.ssl_mode(PgSslMode::Disable);
                let (client, connection) = config
                    .connect(tokio_postgres::NoTls)
                    .await
                    .with_context(target)?;
                spawn_connection(connection);
                Ok(client)
            }
            mode => {
                config.ssl_mode(if mode == SslMode::Require {
                    PgSslMode::Require
                } else {
                    PgSslMode::Prefer
                });
                let tls = tokio_postgres_rustls::MakeRustlsConnect::new(self.tls_config()?);
                let (client, connection) = config.connect(tls).await.with_context(target)?;
                spawn_connection(connection);
                Ok(client)
            }
        }
    }
}

/// Fait vivre la connexion en tâche de fond. Une coupure (réseau, TLS) y est
/// tracée : sans cela, seule la requête suivante échouerait, sans explication.
fn spawn_connection<S, T>(connection: tokio_postgres::Connection<S, T>)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    T: tokio_postgres::tls::TlsStream + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            tracing::debug!("connexion PostgreSQL interrompue : {error}");
        }
    });
}

/// Identifiant SQL entre guillemets. Les noms sont validés en amont
/// ([`crate::config::validate_identifier`]) ; les guillemets protègent des mots réservés.
pub fn quote(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// Nom qualifié `"schema"."table"`
pub fn qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", quote(schema), quote(table))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ssl_modes() {
        assert_eq!(SslMode::parse("disable").unwrap(), SslMode::Disable);
        assert_eq!(SslMode::parse("Prefer").unwrap(), SslMode::Prefer);
        assert_eq!(SslMode::parse("require").unwrap(), SslMode::Require);
        assert_eq!(SslMode::parse("verify-full").unwrap(), SslMode::Require);
        assert!(SslMode::parse("requier").is_err());
        assert!(SslMode::parse("").is_err());
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(
            qualified("cadastre", "edi_parcelles"),
            "\"cadastre\".\"edi_parcelles\""
        );
        assert_eq!(quote("a\"b"), "\"a\"\"b\"");
    }
}
