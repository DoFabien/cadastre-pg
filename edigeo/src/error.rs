//! Types d'erreurs pour le crate edigeo

use thiserror::Error;

/// Erreurs pouvant survenir lors du parsing EDIGEO
#[derive(Debug, Error)]
pub enum EdigeoError {
    /// Erreur d'entrée/sortie lors de la lecture de l'archive
    #[error("erreur d'E/S : {0}")]
    Io(#[from] std::io::Error),

    /// Fichier obligatoire absent de l'archive
    #[error("fichier obligatoire absent de l'archive : {0}")]
    MissingFile(String),

    /// Projection absente ou inconnue dans le fichier GEO
    #[error("projection inconnue : {0}")]
    UnknownProjection(String),

    /// Objet sans géométrie exploitable (il est conservé, sans géométrie)
    #[error("géométrie invalide pour {feature_type} {entity_id} : {reason}")]
    InvalidGeometry {
        /// Identifiant métier de l'objet
        entity_id: String,
        /// Type de l'objet
        feature_type: String,
        /// Explication
        reason: String,
    },
}
