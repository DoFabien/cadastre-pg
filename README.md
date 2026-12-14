# cadastre-pg

Importe le cadastre EDIGEO (PCI vecteur de la DGFiP) dans PostGIS **en conservant l'historique** de chaque objet, millésime après millésime. Exporte aussi en GeoJSON, sans base de données, et importe les documents de filiation informatisés (DFI) des parcelles.

> Une version Node.js historique est disponible sur la branche [`js`](../../tree/js).

## Fonctionnalités

- **Historique fiable** : chaque version d'un objet porte `valid_from` / `valid_to` ; on peut interroger l'état du cadastre à n'importe quelle date importée.
- **Conversion fidèle** : géométries reconstruites depuis la topologie EDIGEO (trous, îlots, multi-polygones), de façon déterministe, sans jamais inventer de contour. Résultats comparés aux GeoJSON d'Etalab et à PostGIS/PROJ.
- **Toute la France** : Lambert-93, coniques conformes CC42 à CC50, UTM des départements d'outre-mer. Reprojection en Rust pur, sans dépendance système (écart avec PROJ < 0,1 mm).
- **Imports incrémentaux et reprenables** : une commune dont les archives n'ont pas changé n'est pas relue ; un import interrompu reprend là où il s'est arrêté.
- **Sûr** : une commune n'est jamais à moitié à jour (une transaction par lot de communes), une archive illisible ne dégrade pas l'existant.
- Tables et colonnes configurables (`full`, `light`, `bati` ou fichier JSON).
- **Filiation des parcelles** : import des DFI de la DGFiP, avec des fonctions SQL pour remonter ou descendre la filiation d'une parcelle et la géocoder quand elle n'a pas de géométrie.

## Installation

### Linux

```sh
curl -L https://github.com/DoFabien/cadastre-pg/releases/latest/download/cadastre-pg-linux-x86_64.tar.gz \
  | sudo tar -xz -C /usr/local/bin
```

### macOS (Apple Silicon)

```sh
curl -L https://github.com/DoFabien/cadastre-pg/releases/latest/download/cadastre-pg-macos-arm64.tar.gz \
  | sudo tar -xz -C /usr/local/bin
```

### Windows

Télécharger le `.zip` depuis les [Releases](../../releases) et extraire `cadastre-pg.exe`.

### Depuis les sources

```sh
cargo build --release
```

Aucune bibliothèque système n'est nécessaire. Côté serveur : PostgreSQL avec l'extension PostGIS.

## Import dans PostGIS

```sh
cadastre-pg -p <CHEMIN> -d <AAAA-MM> [OPTIONS]
```

`<CHEMIN>` est une archive `edigeo-*.tar.bz2` ou un répertoire (parcouru récursivement) contenant les archives **d'un seul millésime**, telles que distribuées sur [cadastre.data.gouv.fr](https://cadastre.data.gouv.fr/datasets/plan-cadastral-informatise). Le nom des archives donne la commune : il ne faut pas les renommer.

```sh
# Premier millésime
cadastre-pg -p /data/edigeo/dep38-2025-04 -d 2025-04 --schema cadastre

# Millésime suivant : seules les différences créent de nouvelles versions
cadastre-pg -p /data/edigeo/dep38-2025-07 -d 2025-07 --schema cadastre --complet
```

Bilan affiché en fin d'import :

```
Millésime 2026-06-01 : 1011 archives (1011 intégrées, 0 inchangées, 0 en échec), 101 communes intégrées, 0 inchangées, en 6.7 s

  table                           créés    modifiés   supprimés   inchangés
  edi_batiments                      62           7          94       87126
  edi_parcelles                    1534         392         670      135772
  …
```

Le code de retour est non nul si au moins une archive est en échec. Quand une feuille d'une commune échoue, les autres feuilles de cette commune ne sont pas intégrées non plus : elles sont comptées à part (« écartées avec leur commune »), de sorte que le total des archives se retrouve toujours.

### Options

| Option | Description | Défaut |
|--------|-------------|--------|
| `-p`, `--path` | Archive `.tar.bz2` ou répertoire | **requis** |
| `-d`, `--date` | Millésime : `AAAA-MM` ou `AAAA-MM-JJ` | **requis** |
| `--schema` | Schéma PostgreSQL cible | `cadastre` |
| `--config` | Préréglage (`full`, `light`, `bati`) ou fichier JSON | `full` |
| `--srid` | SRID des tables (voir [Reprojection](#reprojection)) | `4326` |
| `--precision` | Décimales des coordonnées | `7` en 4326 (≈ 1 cm), `2` sinon |
| `--complet` | Clore les communes connues mais absentes des données (fusions de communes) | non |
| `--force` | Retraiter aussi les communes dont les archives n'ont pas changé | non |
| `--drop-schema` | Supprimer le schéma avant l'import | non |
| `--drop-table` | Supprimer les tables du cadastre (celles de la configuration demandée et celles de la configuration précédente), sans toucher au reste du schéma | non |
| `--skip-indexes` | Ne pas créer les index spatiaux et d'identifiant | non |
| `--jobs` | Archives traitées en parallèle | nombre de cœurs (16 au plus) |
| `--host`, `--port`, `--database`, `--user`, `--password` | Connexion | `$PGHOST`, `$PGPORT`, `$PGDATABASE`, `$PGUSER`, `$PGPASSWORD` |
| `--ssl` | `disable`, `prefer` ou `require` | `$PGSSLMODE` ou `disable` |
| `--sslrootcert` | Autorité de certification du serveur (PEM) | `$PGSSLROOTCERT` |
| `-v`, `-q` | Plus de détails (objets ignorés, géométries corrigées) / silencieux | |

Les variables peuvent aussi être placées dans un fichier `.env`.

Dès que la connexion est chiffrée, **le certificat du serveur est vérifié** (autorités publiques, plus celle donnée par `--sslrootcert`) : toujours avec `--ssl require`, et avec `--ssl prefer` quand le serveur propose le chiffrement. `prefer` ne retombe sur une connexion en clair que si le serveur ne propose pas TLS, jamais après un certificat refusé. Pour un serveur au certificat auto-signé, fournir son autorité avec `--sslrootcert`.

## Historique

### Structure des tables

| Colonne | Rôle |
|---------|------|
| `row_id` | Clé technique d'une version |
| `id` | Identifiant de l'objet : IDU complété en code commune (`39001000AB0237`, `97302000AB0012`), ou identifiant EDIGEO précédé du département pour les objets sans IDU (`39Objet_905605`, `973Objet_12`) |
| `departement`, `commune` | Codes INSEE (`39`, `39001` ; `974`, `97411`) |
| *colonnes de la configuration* | Attributs |
| `geometry` | Géométrie ; un simple point pour les rares objets identifiés dont le contour est inexploitable (voir « Qualité des données ») |
| `valid_from` | Millésime à partir duquel cette version est en vigueur |
| `valid_to` | Millésime à partir duquel elle ne l'est plus ; `NULL` pour la version courante |
| `row_hash` | Empreinte du contenu (géométrie d'origine + attributs), qui sert à détecter les changements |

Rien n'est jamais supprimé : une parcelle disparue (division, réunion, renumérotation, fusion de communes) reste en base avec sa géométrie, sa contenance et sa période de validité. La table contient donc **tous les numéros de parcelle ayant existé** depuis le premier millésime importé (les archives publiques remontent à février 2017).

Un objet inchangé d'un millésime à l'autre garde sa ligne. Un objet modifié (géométrie ou attribut configuré) voit sa version close et une nouvelle créée. Un objet disparu est clos. Il y a au plus une version courante par objet (index unique sur `(commune, id) WHERE valid_to IS NULL`).

```sql
-- État courant
SELECT * FROM cadastre.edi_parcelles WHERE valid_to IS NULL;

-- État au 15 juin 2025
SELECT * FROM cadastre.edi_parcelles
WHERE valid_from <= DATE '2025-06-15' AND (valid_to IS NULL OR valid_to > DATE '2025-06-15');

-- Histoire d'une parcelle
SELECT valid_from, valid_to, contenance FROM cadastre.edi_parcelles
WHERE id = '39001000AB0377' ORDER BY valid_from;

-- Ce qui a changé au millésime 2026-09
SELECT id, valid_from, valid_to FROM cadastre.edi_parcelles
WHERE valid_from = DATE '2026-09-01' OR valid_to = DATE '2026-09-01';
```

Quatre tables internes accompagnent les données : `_communes` (dernier millésime intégré pour chaque commune, et si elle a été close par `--complet`), `_archives` (archives intégrées et leur empreinte, par commune), `_imports` (journal des imports avec leur bilan en JSON) et `_cadastre_pg` (paramètres du schéma). Les noms de colonnes commençant par `_` sont réservés à l'outil.

### Identifiant des parcelles

L'identifiant d'une parcelle se lit `DD CCC PPP SS NNNN` :

| Partie | Colonne | Exemples |
|--------|---------|----------|
| Commune (code INSEE) | `commune` | `39001`, `2A004`, `97411` |
| Préfixe de section | `prefixe` | `000` le plus souvent ; l'ancien code de commune après une fusion (`548`) ; un quartier dans les grandes villes (`801` à `846` à Toulouse) |
| Section, sur 2 caractères | `section` | `AB`, `0A`, et numérique en Alsace-Moselle : `01`, `19` |
| Numéro, sur 4 chiffres dans l'identifiant | `numero` (sans les zéros : `12`) | `39001000AB0012` |

Le préfixe fait partie de l'identité : Toulouse compte 45 sections « AB », une par préfixe. Une référence sans préfixe (commune + section + numéro) peut donc désigner plusieurs parcelles :

```sql
-- Toutes les parcelles « AB 12 » ayant existé à Toulouse, tous préfixes et toutes époques
SELECT id, prefixe, contenance, valid_from, valid_to
FROM cadastre.edi_parcelles
WHERE commune = '31555' AND section = lpad('AB', 2, '0') AND numero = ltrim('0012', '0');
```

Les préréglages `full` et `light` créent les colonnes `prefixe` et `section` (tables des parcelles et des sections). Pour ce type de recherche sur tout l'historique, ajouter un index : `CREATE INDEX ON cadastre.edi_parcelles (commune, section, numero);`

**Fusion de communes.** Quand une commune est absorbée, ses parcelles changent d'identifiant : le code de l'ancienne commune devient le préfixe. Exemple réel (Vaux-sur-Poligny absorbée par Poligny entre 2025-12 et 2026-03) :

| `id` | `commune` | `prefixe` | `valid_from` | `valid_to` |
|------|-----------|-----------|--------------|------------|
| `39548000AB0012` | `39548` | `000` | 2025-12-01 | 2026-03-01 |
| `39434548AB0012` | `39434` | `548` | 2026-03-01 | |

Les deux identifiants restent interrogeables. L'ancienne version n'est close que si l'import est lancé avec `--complet` (voir les règles ci-dessous) ; sinon la commune absente est seulement signalée.

```sql
-- Parcelles d'une commune absorbée et leur identifiant actuel
SELECT o.id AS ancien, n.id AS actuel
FROM cadastre.edi_parcelles o
JOIN cadastre.edi_parcelles n
  ON n.valid_to IS NULL AND n.prefixe = right(o.commune, 3)
 AND n.section = o.section AND n.numero = o.numero
WHERE o.commune = '39548';
```

### Règles

- **Ordre chronologique, commune par commune.** Les millésimes s'importent du plus ancien au plus récent ; un millésime antérieur au dernier intégré pour une des communes fournies est refusé, y compris pour une commune close par `--complet`. Deux départements peuvent en revanche avancer à des rythmes différents dans le même schéma.
- **L'unité de mise à jour est la commune.** Si les archives d'une commune sont identiques à celles du dernier import (même empreinte), elle n'est pas relue. Sinon toutes ses feuilles sont relues et comparées.
- **Archive en échec.** La commune concernée est laissée dans son état précédent, les autres sont importées, et la commande se termine en erreur. Relancer après correction suffit.
- **Archive sans fichier THF.** La DGFiP livre à chaque millésime quelques archives sans leur fichier THF, alors que leurs données sont complètes. Le THF ne donne que l'encodage et l'année : ces archives sont lues avec l'encodage par défaut (ISO-8859-15, celui que déclarent toutes les autres) et comptées dans le bilan. Une archive vide (sans fichier VEC) reste en échec.
- **Réimporter un millésime** est sans effet si rien n'a changé. Seules les communes déjà intégrées à ce millésime sont réexaminées : importer un autre département à la même date est un import ordinaire. Si les données diffèrent (premier import partiel ou erroné), les versions créées à tort sont retirées et celles closes à tort rouvertes : le résultat est celui d'un import correct du premier coup.
- **Communes disparues.** Une commune connue de la base mais absente des données fournies (dans les départements importés) est signalée. Avec `--complet`, ses objets sont clos au millésime importé. À utiliser dès que le répertoire contient bien tout le département : sans cela, après une fusion, les parcelles de l'ancienne commune restent « courantes » en même temps que leurs remplaçantes. Une archive en échec d'une commune présente n'empêche pas la clôture des communes absentes (la DGFiP publie à presque chaque millésime quelques feuilles incomplètes) ; seule une archive dont le nom ne donne pas la commune la fait refuser, puisqu'elle pourrait appartenir à une commune crue absente.
- **Paramètres figés par schéma.** SRID, précision et configuration (tables, colonnes, types d'objets) sont enregistrés à la création ; un import avec des paramètres différents est refusé plutôt que de produire un historique incohérent. La configuration doit définir **exactement les mêmes tables** : en ajouter ou en retirer une est refusé, car toutes les tables d'un schéma avancent ensemble. Pour changer de configuration, utiliser un autre schéma, ou `--drop-table` puis réimporter les millésimes.
- **Un import à la fois par schéma** (verrou PostgreSQL).

### Qualité des données

Les archives de la DGFiP contiennent de rares anomalies, traitées ainsi et comptées dans le bilan :

- contour non fermé ou de surface nulle : aucun polygone n'est inventé. Un objet porteur d'un identifiant cadastral (parcelle, section, commune…) est **conservé avec un simple point**, placé au centre du tracé présent dans l'archive, pour qu'aucun numéro de parcelle ne manque et que l'objet reste localisable (`NULL` si l'archive ne donne aucune coordonnée) ; un objet anonyme (bâtiment, borne…) est **ignoré** ;
- polygone auto-intersectant : conservé, puis **corrigé par PostGIS** (`ST_MakeValid`) à l'insertion. Si la correction ne laisse rien de la dimension d'origine (polygone aplati par l'arrondi des coordonnées), l'objet est enregistré comme un point : jamais de géométrie vide ;
- coordonnée illisible dans l'archive : l'arc ou le nœud concerné est écarté en entier (aucun tracé n'est interpolé), et les objets qui s'appuient dessus sont traités comme ceux au contour non fermé ;
- objet décrit différemment par plusieurs feuilles (typiquement le contour communal) : un seul exemplaire est conservé, toujours celui de la première feuille par ordre de nom ;
- attribut non convertible dans le type demandé : `NULL`, avec un exemple dans le bilan.

`-v` donne le détail objet par objet.

Les parcelles réduites à un point sont rares (6 sur 137 812 dans le Territoire de Belfort, toutes de 1 à 3 m², absentes des fichiers dérivés d'Etalab). Elles gardent leur numéro, leur contenance et leur historique ; le point les situe au mètre près, ce qui suffit pour un géocodage ou une recherche de parcelles voisines, mais leur surface géométrique est nulle :

```sql
-- Parcelles sans contour exploitable
SELECT id, contenance, valid_from, valid_to
FROM cadastre.edi_parcelles
WHERE ST_Dimension(geometry) < 2 OR geometry IS NULL;
```

## Configuration

Préréglages embarqués :

- **`full`** : communes, sections, subdivisions de section, parcelles, bâtiments, subdivisions fiscales, numéros de voie, objets topographiques ;
- **`light`** : communes, sections, parcelles ;
- **`bati`** : bâtiments, avec les parcelles sur lesquelles ils sont bâtis.

Fichier JSON personnalisé :

```json
{
  "PARCELLE_id": {
    "table": "parcelles",
    "fields": [
      { "source": "PREFIXE", "target": "prefixe" },
      { "source": "SECTION", "target": "section" },
      { "source": "TEX", "target": "numero" },
      { "source": "SUPF", "target": "contenance", "data_type": "integer" },
      { "source": "IDU_SECTION", "target": "section_id", "prefix_dep": true },
      { "source": "updateDate", "target": "maj", "data_type": "date" }
    ]
  },
  "BATIMENT_id": {
    "table": "batiments",
    "fields": [
      { "source": "DUR", "target": "dur", "data_type": "integer" },
      { "source": "IDU_PARCELLES", "target": "parcelle_ids", "prefix_dep": true }
    ]
  }
}
```

- La clé est le type d'objet EDIGEO (`PARCELLE_id`, `BATIMENT_id`, `TLINE_id`…).
- `source` : un attribut de l'objet (`TEX`, `SUPF`, `DUR`…), une information d'actualité (`createDate`, `updateDate`), ou une valeur calculée :
  - `PREFIXE`, `SECTION`, `NUMERO` : composantes de l'identifiant de l'objet (parcelle, section, subdivision de section), sur 3, 2 et 4 caractères ;
  - `IDU_COMMUNE`, `IDU_SECTION` : identifiants de la commune et de la section de la feuille ;
  - `IDU_PARCELLES` : tableau des parcelles liées à l'objet.
- `data_type` : `text` (défaut), `integer`, `smallint`, `bigint`, `float`, `date`.
- `prefix_dep` : préfixe la valeur par le département, comme pour `id`.
- Les colonnes `id`, `departement`, `commune`, `geometry`, `valid_from`, `valid_to` sont toujours présentes et ne se configurent pas.
- Seules les colonnes configurées comptent pour détecter une modification.

## Reprojection

| EPSG | Système |
|------|---------|
| 2154 | RGF93 / Lambert-93 |
| 3942 à 3950 | RGF93 / CC42 à CC50 |
| 5490 | RGAF09 / UTM 20N (Guadeloupe, Martinique, Saint-Martin, Saint-Barthélemy) |
| 2972 | RGFG95 / UTM 22N (Guyane) |
| 2975 | RGR92 / UTM 40S (La Réunion) |
| 4471 | RGM04 / UTM 38S (Mayotte) |
| 4467 | RGSPM06 / UTM 21N (Saint-Pierre-et-Miquelon) |
| 4326 | WGS 84 |
| 3857 | Pseudo-Mercator |
| 2970 | Guadeloupe 1948 / UTM 20N (anciens millésimes) |
| 2973 | Martinique 1938 / UTM 20N (anciens millésimes) |
| 2969 | Fort Marigot / UTM 20N (anciens millésimes de Saint-Martin et Saint-Barthélemy) |

Le système d'origine est lu dans chaque archive ; `--srid` choisit le système de sortie parmi cette liste. Pour un autre système, importer puis utiliser `ST_Transform` dans PostGIS.

**Anciens millésimes des Antilles.** Jusqu'à leur passage en RGAF09, la Guadeloupe et la Martinique sont publiées en Guadeloupe 1948 et Martinique 1938. Ces systèmes sont convertis vers RGAF09 par les similitudes à 7 paramètres de l'EPSG (5492, 5491, 5493), celles qu'a appliquées la DGFiP : une parcelle inchangée entre 2017 et 2026 se superpose à 5 mm près (médiane), contre environ 60 cm avec la transformation directe vers WGS 84 que PROJ choisirait pour `ST_Transform(g, 4326)`. Le résultat est celui de `ST_Transform(ST_Transform(g, 5490), cible)`. Les archives de Saint-Martin et Saint-Barthélemy (communes 97127 et 97123) se déclarent en Guadeloupe 1948 alors que leurs coordonnées sont en Fort Marigot : elles sont lues en Fort Marigot, faute de quoi elles seraient décalées d'environ 670 m.

## Export GeoJSON

```sh
cadastre-pg to-geojson -p <CHEMIN> -o <SORTIE> [--srid 4326] [--precision 7] [--jobs N]
```

Écrit un fichier par type d'objet et par archive : `<SORTIE>/<archive>/<type>.geojson`. Sans `--srid`, les coordonnées restent dans le système de l'archive ; avec `--srid 4326`, les fichiers suivent la RFC 7946.

Les options de l'export se placent **après** `to-geojson` : une option de l'import placée avant (`cadastre-pg --srid 4326 to-geojson …`) est refusée, au lieu d'être ignorée. Comme le répertoire de sortie est nommé d'après l'archive, deux archives de même nom (deux millésimes de la même feuille) ne peuvent pas être exportées dans la même commande. Les archives sont traitées en parallèle (`--jobs`, par défaut le nombre de cœurs).

## Documents de filiation (DFI)

Les [documents de filiation informatisés](https://www.data.gouv.fr/datasets/documents-de-filiation-informatises-dfi-des-parcelles) décrivent, depuis l'informatisation du cadastre, chaque opération qui transforme des parcelles mères en parcelles filles : division, réunion, remaniement, passage au domaine public. Ils permettent de suivre une parcelle disparue jusqu'à ses descendantes, et de géocoder une parcelle qui n'a pas de géométrie dans l'historique du cadastre.

```sh
cadastre-pg dfi millesimes                  # millésimes publiés sur data.gouv.fr
cadastre-pg dfi import --purge              # télécharge le plus récent, l'importe, supprime les archives
cadastre-pg dfi fonctions                   # réinstalle les fonctions SQL sans réimporter
```

La connexion se règle comme pour l'import du cadastre (options `--host`, `--database`… ou variables `PG*`).

| Option de `dfi import` | Rôle |
|---|---|
| `--millesime AAAA-MM` | Un autre millésime que le plus récent |
| `--zip FICHIER` (répétable) | Archives locales au lieu du téléchargement |
| `--schema dfi` | Schéma cible |
| `--parcelles cadastre.edi_parcelles` | Table historisée des parcelles utilisée par le géocodage |
| `--cache-dir dfi-archives` | Répertoire des téléchargements et des extractions 7z |
| `--purge` | Supprime en fin d'import les archives téléchargées et les extractions 7z (jamais les archives `--zip`) |
| `--jobs 8` | Fichiers départementaux chargés en parallèle, chacun en mémoire avec ses flux de chargement : compter jusqu'à 200 Mo par fichier, soit environ 1,5 Go à 8 |
| `--unlogged` | Tables non journalisées : import presque deux fois plus rapide, mais PostgreSQL les vide après un arrêt brutal du serveur ; l'import suivant les recharge |
| `--force` | Réimporte le millésime déjà en place |
| `--allow-partial` | Accepte un millésime où des départements manquent |

Chaque millésime DFI est un historique complet : l'import **remplace** le précédent. Les tables sont chargées et indexées dans le schéma `<schéma>_import`, puis basculées dans le schéma cible en une transaction : une lecture voit l'ancien millésime ou le nouveau, jamais des tables vides ou partielles. La bascule attend la fin des lectures en cours, et les lectures suivantes attendent la bascule. Un schéma `<schéma>_import` qui ne vient pas d'un import DFI n'est jamais supprimé : l'import est refusé. Les droits accordés (`GRANT`) sur les tables remplacées sont reportés sur les nouvelles. Un seul import DFI à la fois par schéma.

Un millésime déjà en place n'est pas rechargé : il est reconnu avant tout téléchargement si le serveur annonce les mêmes archives (adresse, taille, `ETag`, date de modification) que lors de l'import, sinon à l'empreinte des archives. Seul le dernier import compte : revenir à un millésime antérieur le recharge.

Les archives sont reconnues à leur signature, pas à leur extension : un zip de fichiers départementaux (depuis 2026), ou un 7z contenant un zip par département (2025, parfois nommé `.zip`). L'import échoue s'il manque un des 101 départements, sauf avec `--allow-partial`, et toujours si les archives mélangent deux millésimes. Un millésime complet (21 millions de mouvements, 47 millions de liens) se charge en un peu plus d'une minute, index compris.

### Tables

`dfi.mouvement` : une ligne par lot d'analyse, c'est-à-dire par opération transformant des parcelles mères en parcelles filles.

| Colonne | Contenu |
|---|---|
| `id` | Identifiant interne, réattribué à chaque import |
| `commune`, `prefixe`, `dfi_num`, `lot_num` | Clé stable du lot |
| `date_validation` | Date de validation du DFI (pas la date de l'acte) |
| `nature` | Nature du DFI, libellés dans `dfi.nature` |
| `nb_meres`, `nb_filles` | Nombre de parcelles de chaque côté |

`dfi.filiation` : une ligne par couple (mère, fille) d'un mouvement.

| Colonne | Contenu |
|---|---|
| `mere` | Identifiant à 14 caractères, comme `edi_parcelles.id`. `NULL` : fille issue du domaine non cadastré |
| `fille` | Identifiant à 14 caractères. `NULL` : mère passée au domaine public |
| `mouvement_id` | Mouvement à l'origine du lien |

`dfi._dfi_imports` journalise chaque import (millésime, empreinte et provenance des archives, compteurs, durées). Ce journal est distinct de `_imports`, celui de l'import du cadastre : les deux imports peuvent partager un schéma.

### Fonctions

```sql
SELECT * FROM dfi.descendants('900010000D0095');
SELECT * FROM dfi.ancetres('90001000AH0014');
SELECT * FROM dfi.geocode('900010000D0095');
```

`descendants` et `ancetres` renvoient chaque parcelle liée, le nombre de mouvements qui la sépare de la parcelle demandée, et le mouvement concerné. Un second argument limite la profondeur (100 par défaut) : `dfi.descendants('900010000D0095', 1)` ne renvoie que les filles.

`geocode` renvoie une ligne : `parcelle, methode, geom, sources, niveau, complet, deborde`. Elle essaie dans l'ordre :

1. `directe` : la parcelle a une géométrie dans la table des parcelles (sa version la plus récente qui en a une).
2. `descendants` : pour une parcelle disparue, réunion des premières descendantes géocodées de chaque branche.
3. `ancetres` : pour une parcelle trop récente, réunion des premières ancêtres géocodées de chaque branche.

`methode` est `NULL` si rien n'est trouvé. `sources` liste les parcelles dont la géométrie est utilisée. La géométrie est fidèle quand `complet` est vrai et `deborde` faux :

- `complet` faux : une branche n'aboutit à aucune géométrie (passage au domaine public, par exemple), la géométrie ne couvre pas toute l'emprise ;
- `deborde` vrai : la géométrie peut dépasser l'emprise réelle (réunion avec d'autres parcelles en descendant, division en remontant).

La fonction n'est installée que si la table des parcelles existe avec les colonnes `id`, `geometry`, `valid_from` et `valid_to` ; sinon, celle d'un import précédent est supprimée. Une version de parcelle sans géométrie est ignorée.

### Limites des données

- Les DFI commencent à l'informatisation du cadastre (1985 à 1990 selon le département, 2011 à Mayotte). Une parcelle jamais modifiée depuis n'y figure pas.
- Les remembrements et les fusions de communes ne produisent pas de DFI : la chaîne s'interrompt à ces endroits.
- Le format attendu est celui du descriptif DGFiP de janvier 2025 (en-tête de 76 caractères). Un fichier d'un autre format est rejeté, pas importé de travers.

## Performances

Territoire de Belfort (1 011 archives, 785 000 objets, 10 tables), PostGIS local :

| Scénario | Durée |
|----------|-------|
| Premier import | 12 s |
| Millésime suivant, toutes les archives relues | 7 s |
| Millésime suivant, 27 communes sur 101 inchangées | 6 s |
| Réimport identique | 1 s |

## Développement

```sh
cargo test --workspace            # tests unitaires et tests sur archives réelles
cargo clippy --workspace --all-targets
```

Les tests d'intégration de l'historique ont besoin d'une base PostGIS :

```sh
docker run -d --name cadastre-pg-test -e POSTGRES_PASSWORD=test -e POSTGRES_DB=cadastre_test \
  -p 127.0.0.1:54329:5432 postgis/postgis:16-3.4

PGHOST=127.0.0.1 PGPORT=54329 PGUSER=postgres PGPASSWORD=test PGDATABASE=cadastre_test \
  cargo test --workspace -- --include-ignored
```

Le dépôt contient deux crates : [`edigeo`](edigeo/) (lecture du format) et `cadastre-pg` (import PostGIS, export GeoJSON, ligne de commande).

## Migration depuis la version 0.4

Le format des tables a changé (`row_hash` remplace `geometry_hash`, colonne `commune` ajoutée) et l'ancien historique n'était pas fiable (`valid_to` n'était jamais renseigné). Un schéma créé par une version antérieure (y compris une préversion de la 0.5) est détecté et refusé : réimporter les millésimes dans l'ordre, dans un nouveau schéma ou avec `--drop-schema`.

- `--dep` est obsolète : le département vient du nom des archives.
- `hash_geom` et le mapping de la colonne `id` dans les configurations sont ignorés.
- La bibliothèque PROJ n'est plus utilisée ; les SRID de sortie sont ceux du tableau ci-dessus.
- `--ssl require` vérifie désormais réellement le certificat du serveur.
- Les objets sans IDU des départements d'outre-mer sont préfixés du département sur trois chiffres (`971Objet_…`), et non plus de `97`.

## Licence

MIT. Les archives de test proviennent du plan cadastral informatisé (DGFiP, Licence Ouverte 2.0).
