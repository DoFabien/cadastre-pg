-- Parcours de la filiation dans les deux sens. La parcelle demandée n'est
-- jamais sa propre parente ; entre deux mouvements qui mènent à une parcelle
-- au même niveau, celui de plus petit identifiant est retenu.

CREATE OR REPLACE FUNCTION {schema}.descendants(p text, profondeur_max integer DEFAULT 100)
RETURNS TABLE (parcelle text, niveau integer, mouvement_id integer, date_validation date, nature smallint)
LANGUAGE sql STABLE PARALLEL SAFE
AS $$
    WITH RECURSIVE r(id, niv, mvt) AS (
        SELECT f.fille, 1, f.mouvement_id
        FROM {schema}.filiation f
        WHERE f.mere = p AND f.fille IS NOT NULL AND profondeur_max >= 1
      UNION
        SELECT f.fille, r.niv + 1, f.mouvement_id
        FROM r
        JOIN {schema}.filiation f ON f.mere = r.id
        WHERE f.fille IS NOT NULL AND f.fille <> r.id AND r.niv < profondeur_max
    )
    SELECT d.id, d.niv, d.mvt, m.date_validation, m.nature
    FROM (
        SELECT DISTINCT ON (r.id) r.id, r.niv, r.mvt FROM r
        WHERE r.id <> p
        ORDER BY r.id, r.niv, r.mvt
    ) d
    JOIN {schema}.mouvement m ON m.id = d.mvt
    ORDER BY d.niv, d.id
$$;

COMMENT ON FUNCTION {schema}.descendants(text, integer) IS
    'Toutes les parcelles issues de la parcelle p, avec le nombre de mouvements qui les en sépare et le mouvement qui les a créées.';

CREATE OR REPLACE FUNCTION {schema}.ancetres(p text, profondeur_max integer DEFAULT 100)
RETURNS TABLE (parcelle text, niveau integer, mouvement_id integer, date_validation date, nature smallint)
LANGUAGE sql STABLE PARALLEL SAFE
AS $$
    WITH RECURSIVE r(id, niv, mvt) AS (
        SELECT f.mere, 1, f.mouvement_id
        FROM {schema}.filiation f
        WHERE f.fille = p AND f.mere IS NOT NULL AND profondeur_max >= 1
      UNION
        SELECT f.mere, r.niv + 1, f.mouvement_id
        FROM r
        JOIN {schema}.filiation f ON f.fille = r.id
        WHERE f.mere IS NOT NULL AND f.mere <> r.id AND r.niv < profondeur_max
    )
    SELECT a.id, a.niv, a.mvt, m.date_validation, m.nature
    FROM (
        SELECT DISTINCT ON (r.id) r.id, r.niv, r.mvt FROM r
        WHERE r.id <> p
        ORDER BY r.id, r.niv, r.mvt
    ) a
    JOIN {schema}.mouvement m ON m.id = a.mvt
    ORDER BY a.niv, a.id
$$;

COMMENT ON FUNCTION {schema}.ancetres(text, integer) IS
    'Toutes les parcelles dont est issue la parcelle p, avec le nombre de mouvements qui les en sépare et le mouvement qui les a supprimées.';
