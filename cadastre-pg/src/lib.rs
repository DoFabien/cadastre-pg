//! Import du cadastre EDIGEO (PCI vecteur de la DGFiP) vers PostGIS, avec
//! historique des versions, et export GeoJSON.
//!
//! - [`import`] : import d'un millésime dans PostGIS ;
//! - [`geojson`] : export GeoJSON sans base de données ;
//! - [`dfi`] : import des documents de filiation informatisés (DFI) ;
//! - [`config`] : choix des tables et des colonnes ;
//! - [`reproject`] : reprojection en Rust pur des systèmes français.

#![warn(missing_docs)]

pub mod cli;
pub mod config;
pub mod date;
pub mod db;
pub mod dfi;
pub mod geojson;
pub mod import;
pub mod record;
pub mod reproject;
pub mod wkb;
