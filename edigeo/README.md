# edigeo

Bibliothèque Rust de lecture du format EDIGEO (AFNOR NF Z 52000) tel que le produit la DGFiP pour le plan cadastral informatisé (PCI vecteur).

- Lit directement les archives `.tar.bz2` de [cadastre.data.gouv.fr](https://cadastre.data.gouv.fr/datasets/plan-cadastral-informatise).
- Reconstruit les géométries depuis la topologie (arcs, faces) : polygones à trous, îlots, multi-polygones, lignes et points.
- **Déterministe** : anneaux extérieurs dans le sens trigonométrique, trous dans le sens horaire, premier sommet et ordre des parties fixés. Deux lectures du même fichier donnent exactement le même résultat.
- **N'invente rien, ne perd rien** : un contour non fermé ou de surface nulle n'est ni refermé ni remplacé par une enveloppe. L'objet est restitué avec ses attributs, une géométrie `None` et, pour le situer, une `approximate_position` (centre du tracé présent dans l'archive) ; la raison est listée dans `ParseResult::errors`.
- Restitue les attributs, les dates de création et de mise à jour (fichier QAL) et les relations entre objets (bâtiment ↔ parcelle, numéro de voie ↔ parcelle…).
- Reconnaît les systèmes de coordonnées réellement utilisés : Lambert-93, CC42 à CC50, UTM d'outre-mer.

La norme n'est pas suivie à la lettre : la référence est ce que la DGFiP produit réellement. Par exemple, une archive livrée sans son fichier THF est lue avec l'encodage par défaut (`ParseResult::thf_missing`), puisque ses données sont complètes. La bibliothèque est testée sur des archives réelles de métropole et d'outre-mer (`tests/fixtures`).

## Usage

```toml
[dependencies]
edigeo = "0.5"
```

```rust,no_run
use std::path::Path;

fn main() -> Result<(), edigeo::EdigeoError> {
    let result = edigeo::parse(Path::new("edigeo-39001000AB01.tar.bz2"))?;

    println!("EPSG:{}", result.projection.epsg); // 2154
    if let Some(archive) = &result.archive {
        println!("commune {} ({})", archive.commune, archive.departement());
    }

    for parcelle in &result.features["PARCELLE_id"] {
        // `id` : l'IDU de l'objet, à défaut son identifiant EDIGEO
        // `geometry` : un `Option<geo::Geometry>` dans la projection de l'archive,
        //              `None` si le contour décrit dans l'archive est inexploitable
        // `properties` : attributs (TEX, SUPF…) et actualité (createDate, updateDate…)
        println!("{} : {:?} m²", parcelle.id, parcelle.properties.get("SUPF"));
    }

    // Relations : par exemple les parcelles sur lesquelles un bâtiment est construit
    for relation in result.relations.iter().filter(|r| r.kind == "BATIMENT_PARCELLE") {
        println!("{} → {}", relation.members[0].id, relation.members[1].id);
    }

    // Géométries qui n'ont pas pu être reconstruites, avec la raison
    for error in &result.errors {
        eprintln!("{error}");
    }
    Ok(())
}
```

Un outil d'inspection est fourni :

```sh
cargo run --release -p edigeo --example inspect -- chemin/vers/archives
```

## Types d'objets

| Type EDIGEO | Contenu |
|-------------|---------|
| `COMMUNE_id` | Commune |
| `SECTION_id`, `SUBDSECT_id` | Section cadastrale, subdivision de section (feuille) |
| `PARCELLE_id` | Parcelle |
| `BATIMENT_id` | Bâtiment |
| `SUBDFISC_id` | Subdivision fiscale |
| `LIEUDIT_id` | Lieu-dit |
| `NUMVOIE_id` | Numéro de voie |
| `TRONROUTE_id`, `TRONFLUV_id`, `ZONCOMMUNI_id` | Voies, cours d'eau, zones de communication |
| `TSURF_id`, `TLINE_id`, `TPOINT_id` | Objets topographiques surfaciques, linéaires, ponctuels |
| `BORNE_id`, `BOULON_id`, `CROIX_id`, `PTCANV_id`, `SYMBLIM_id` | Bornes, repères, points de canevas, symboles de limite |

## Licence

MIT. Les archives de test proviennent du plan cadastral informatisé (DGFiP, Licence Ouverte 2.0).
