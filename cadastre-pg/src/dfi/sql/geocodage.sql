-- Géocodage d'une parcelle par la filiation. `{parcelles}` est la table
-- historisée des parcelles (colonnes id, geometry, valid_from, valid_to).
-- Une version de parcelle sans géométrie est ignorée partout.

CREATE OR REPLACE FUNCTION {schema}.geocode(
    p text,
    profondeur_max integer DEFAULT 100,
    OUT parcelle text,
    OUT methode text,
    OUT geom geometry,
    OUT sources text[],
    OUT niveau integer,
    OUT complet boolean,
    OUT deborde boolean
)
LANGUAGE plpgsql STABLE PARALLEL SAFE
AS $$
#variable_conflict use_column
BEGIN
    parcelle := p;

    -- 1. La parcelle a une géométrie : la version la plus récente qui en a une.
    SELECT ST_Multi(c.geometry) INTO geom
    FROM {parcelles} c
    WHERE c.id = p AND c.geometry IS NOT NULL
    ORDER BY c.valid_to DESC NULLS FIRST, c.valid_from DESC
    LIMIT 1;
    IF FOUND THEN
        methode := 'directe';
        sources := ARRAY[p];
        niveau := 0;
        complet := true;
        deborde := false;
        RETURN;
    END IF;

    -- 2. Parcelle disparue : on descend chaque branche jusqu'à la première
    --    descendante qui a une géométrie, et on réunit ces géométries (dans
    --    leur version la plus ancienne, la plus proche de la parcelle).
    WITH RECURSIVE r(id, niv, geo, deb) AS (
        SELECT p, 0, false, false
      UNION
        SELECT f.fille, r.niv + 1,
               f.fille IS NOT NULL AND EXISTS (SELECT 1 FROM {parcelles} c WHERE c.id = f.fille AND c.geometry IS NOT NULL),
               r.deb OR m.nb_meres > 1
        FROM r
        JOIN {schema}.filiation f ON f.mere = r.id
        JOIN {schema}.mouvement m ON m.id = f.mouvement_id
        WHERE NOT r.geo AND r.niv < profondeur_max AND f.fille IS DISTINCT FROM r.id
    ),
    src AS (
        SELECT r.id, min(r.niv) AS niv, bool_or(r.deb) AS deb FROM r WHERE r.geo GROUP BY r.id
    )
    SELECT ST_Multi(ST_Union(v.geometry)),
           array_agg(src.id ORDER BY src.id),
           max(src.niv),
           bool_or(src.deb),
           NOT EXISTS (
               SELECT 1 FROM r
               WHERE r.niv > 0 AND NOT r.geo
                 AND (r.id IS NULL
                      OR r.niv >= profondeur_max
                      OR NOT EXISTS (SELECT 1 FROM {schema}.filiation f WHERE f.mere = r.id))
           )
    INTO geom, sources, niveau, deborde, complet
    FROM src
    CROSS JOIN LATERAL (
        SELECT c.geometry FROM {parcelles} c
        WHERE c.id = src.id AND c.geometry IS NOT NULL
        ORDER BY c.valid_from
        LIMIT 1
    ) v;
    IF geom IS NOT NULL THEN
        methode := 'descendants';
        RETURN;
    END IF;

    -- 3. Parcelle trop récente pour avoir une géométrie : on remonte chaque
    --    branche jusqu'à la première ancêtre qui en a une (dans sa version la
    --    plus récente).
    WITH RECURSIVE r(id, niv, geo, deb) AS (
        SELECT p, 0, false, false
      UNION
        SELECT f.mere, r.niv + 1,
               f.mere IS NOT NULL AND EXISTS (SELECT 1 FROM {parcelles} c WHERE c.id = f.mere AND c.geometry IS NOT NULL),
               r.deb OR m.nb_filles > 1
        FROM r
        JOIN {schema}.filiation f ON f.fille = r.id
        JOIN {schema}.mouvement m ON m.id = f.mouvement_id
        WHERE NOT r.geo AND r.niv < profondeur_max AND f.mere IS DISTINCT FROM r.id
    ),
    src AS (
        SELECT r.id, min(r.niv) AS niv, bool_or(r.deb) AS deb FROM r WHERE r.geo GROUP BY r.id
    )
    SELECT ST_Multi(ST_Union(v.geometry)),
           array_agg(src.id ORDER BY src.id),
           max(src.niv),
           bool_or(src.deb),
           NOT EXISTS (
               SELECT 1 FROM r
               WHERE r.niv > 0 AND NOT r.geo
                 AND (r.id IS NULL
                      OR r.niv >= profondeur_max
                      OR NOT EXISTS (SELECT 1 FROM {schema}.filiation f WHERE f.fille = r.id))
           )
    INTO geom, sources, niveau, deborde, complet
    FROM src
    CROSS JOIN LATERAL (
        SELECT c.geometry FROM {parcelles} c
        WHERE c.id = src.id AND c.geometry IS NOT NULL
        ORDER BY c.valid_to DESC NULLS FIRST, c.valid_from DESC
        LIMIT 1
    ) v;
    IF geom IS NOT NULL THEN
        methode := 'ancetres';
        RETURN;
    END IF;

    sources := NULL;
    niveau := NULL;
    complet := NULL;
    deborde := NULL;
END
$$;

COMMENT ON FUNCTION {schema}.geocode(text, integer) IS
    'Géométrie d''une parcelle, au besoin par la filiation. methode : directe (la parcelle a une géométrie), descendants (réunion des premières descendantes géocodées de chaque branche), ancetres (réunion des premières ancêtres géocodées), NULL si rien n''est trouvé. sources : parcelles dont la géométrie est utilisée. complet : toutes les branches aboutissent à une géométrie. deborde : la géométrie peut dépasser l''emprise réelle (réunion avec d''autres parcelles en descendant, division en remontant).';
