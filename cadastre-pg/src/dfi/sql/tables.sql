-- Tables de l'import DFI. `{schema}` est remplacé par le schéma de travail
-- (`<schéma>_import`) : les tables sont chargées et indexées à l'écart, puis
-- basculées dans le schéma cible en une transaction.

CREATE TABLE {schema}.mouvement (
    id              integer  NOT NULL,
    commune         text     NOT NULL,
    prefixe         text     NOT NULL,
    dfi_num         integer  NOT NULL,
    lot_num         integer  NOT NULL,
    date_validation date     NOT NULL,
    nature          smallint NOT NULL,
    nb_meres        smallint NOT NULL,
    nb_filles       smallint NOT NULL
);

COMMENT ON TABLE {schema}.mouvement IS
    'Lots d''analyse des documents de filiation informatisés (DFI, DGFiP) : une ligne par opération transformant des parcelles mères en parcelles filles.';
COMMENT ON COLUMN {schema}.mouvement.id IS
    'Identifiant interne, réattribué à chaque import. La clé stable est (commune, prefixe, dfi_num, lot_num).';
COMMENT ON COLUMN {schema}.mouvement.commune IS 'Code INSEE de la commune (5 caractères).';
COMMENT ON COLUMN {schema}.mouvement.prefixe IS
    'Préfixe de section (000 par défaut, code de l''ancienne commune pour une commune absorbée, quartier à Marseille).';
COMMENT ON COLUMN {schema}.mouvement.dfi_num IS 'Numéro du DFI, propre à chaque couple (commune, préfixe).';
COMMENT ON COLUMN {schema}.mouvement.lot_num IS 'Numéro du lot d''analyse dans le DFI.';
COMMENT ON COLUMN {schema}.mouvement.date_validation IS
    'Date de validation du DFI dans l''application de gestion du cadastre (pas la date de l''acte).';
COMMENT ON COLUMN {schema}.mouvement.nature IS 'Nature du DFI, voir la table nature.';
COMMENT ON COLUMN {schema}.mouvement.nb_meres IS 'Nombre de parcelles mères (0 = extraction du domaine non cadastré).';
COMMENT ON COLUMN {schema}.mouvement.nb_filles IS 'Nombre de parcelles filles (0 = passage au domaine public).';

CREATE TABLE {schema}.filiation (
    mere         text,
    fille        text,
    mouvement_id integer NOT NULL
);

COMMENT ON TABLE {schema}.filiation IS
    'Liens de filiation : une ligne par couple (parcelle mère, parcelle fille) d''un même mouvement.';
COMMENT ON COLUMN {schema}.filiation.mere IS
    'Identifiant de la parcelle mère (14 caractères). NULL : la fille est issue du domaine non cadastré.';
COMMENT ON COLUMN {schema}.filiation.fille IS
    'Identifiant de la parcelle fille (14 caractères). NULL : la mère est passée au domaine public.';
COMMENT ON COLUMN {schema}.filiation.mouvement_id IS 'Mouvement (mouvement.id) à l''origine du lien.';

CREATE TABLE {schema}.nature (
    code    smallint PRIMARY KEY,
    libelle text NOT NULL
);

COMMENT ON TABLE {schema}.nature IS 'Natures de DFI (descriptif DGFiP de janvier 2025).';

INSERT INTO {schema}.nature (code, libelle) VALUES
    (1, 'Document d''arpentage'),
    (2, 'Croquis de conservation'),
    (4, 'Remaniement'),
    (5, 'Document d''arpentage numérique'),
    (6, 'Lotissement numérique'),
    (7, 'Lotissement'),
    (8, 'Rénovation');
