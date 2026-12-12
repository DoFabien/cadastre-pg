//! Construction des géométries à partir de la topologie EDIGEO
//!
//! Les surfaces EDIGEO sont décrites par des faces, elles-mêmes bordées par des
//! arcs. Ce module reconstitue des polygones **valides et canoniques** :
//!
//! 1. les arcs cités un nombre pair de fois pour un objet sont intérieurs
//!    (arc pendant dans une face, ou frontière entre deux faces du même objet) :
//!    ils sont écartés, de même que les segments parcourus en aller-retour ;
//! 2. les arcs restants doivent se refermer, par égalité exacte des extrémités
//!    (les nœuds partagés ont strictement les mêmes coordonnées) ;
//! 3. leurs segments forment un graphe planaire dont on parcourt les faces : à
//!    chaque sommet, le contour d'une face repart par le segment voisin dans
//!    l'ordre angulaire. Deux contours qui se touchent, même en plusieurs
//!    sommets, ne peuvent donc pas être confondus ni se croiser ;
//! 4. chaque segment de frontière sépare l'intérieur de l'extérieur : de proche
//!    en proche depuis l'extérieur, chaque face est classée, et l'emboîtement
//!    des ensembles disjoints (île dans un trou…) est résolu ;
//! 5. chaque face intérieure donne un polygone, avec ses trous ; le résultat
//!    est normalisé : enveloppes en sens anti-horaire, trous en sens horaire,
//!    chaque anneau démarre à son sommet le plus petit, trous et polygones
//!    sont triés.
//!
//! La même entrée produit donc toujours exactement la même géométrie, quels que
//! soient l'ordre, le sens et les identifiants des arcs. Aucune géométrie n'est
//! inventée : un contour qui ne se referme pas est signalé comme erreur au lieu
//! d'être « réparé ».

use std::cmp::Ordering;
use std::collections::HashMap;

use geo::{Coord, Geometry, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon};

/// Clé exacte d'une coordonnée (égalité bit à bit, `-0.0` assimilé à `0.0`)
type CoordKey = (u64, u64);

#[inline]
fn key(c: Coord) -> CoordKey {
    // `+ 0.0` normalise -0.0 en +0.0
    ((c.x + 0.0).to_bits(), (c.y + 0.0).to_bits())
}

#[inline]
fn cmp_coord(a: &Coord, b: &Coord) -> Ordering {
    a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y))
}

/// Motif d'échec de construction d'une surface
#[derive(Debug, Clone, PartialEq)]
pub enum SurfaceError {
    /// Aucun arc exploitable (faces ou arcs absents du fichier)
    NoBoundary,
    /// Des arcs ne forment pas un contour fermé
    UnclosedBoundary {
        /// Nombre de chaînes d'arcs restées ouvertes
        open_chains: usize,
        /// Plus grand écart entre les deux extrémités d'une chaîne ouverte
        max_gap: f64,
    },
    /// Les contours se referment mais n'entourent aucune surface
    EmptySurface,
}

impl std::fmt::Display for SurfaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoBoundary => write!(f, "aucun arc ne borde la surface"),
            Self::UnclosedBoundary {
                open_chains,
                max_gap,
            } => write!(
                f,
                "contour non fermé ({open_chains} chaîne(s) ouverte(s), écart maximal {max_gap:.3})"
            ),
            Self::EmptySurface => write!(f, "contour fermé de surface nulle"),
        }
    }
}

/// Construit la surface bordée par un ensemble d'arcs.
///
/// `arcs` contient les arcs de toutes les faces de l'objet, **avec leurs
/// répétitions** : un arc présent un nombre pair de fois est intérieur à la
/// surface et ignoré.
pub fn build_surface(arcs: &[(&str, &[Coord])]) -> Result<Geometry, SurfaceError> {
    // 1. Parité : ne garder que les arcs de frontière
    let mut counts: HashMap<&str, (usize, &[Coord])> = HashMap::new();
    for (id, coords) in arcs {
        counts.entry(id).or_insert((0, coords)).0 += 1;
    }
    let mut boundary: Vec<(&str, &[Coord])> = counts
        .into_iter()
        .filter(|(_, (count, coords))| count % 2 == 1 && coords.len() >= 2)
        .map(|(id, (_, coords))| (id, coords))
        .collect();
    // Ordre déterministe, indépendant de l'ordre du fichier
    boundary.sort_by(|a, b| a.0.cmp(b.0));

    if boundary.is_empty() {
        return Err(SurfaceError::NoBoundary);
    }

    // 2. Chaînage des arcs
    let (_, open) = chain_arcs(&boundary);
    if !open.is_empty() {
        let max_gap = open
            .iter()
            .map(|chain| {
                let (a, b) = (chain[0], chain[chain.len() - 1]);
                (a.x - b.x).hypot(a.y - b.y)
            })
            .fold(0.0, f64::max);
        return Err(SurfaceError::UnclosedBoundary {
            open_chains: open.len(),
            max_gap,
        });
    }

    // 3 à 5. Faces du graphe planaire, classement, polygones normalisés
    let mut polygons = Graph::new(&boundary).polygons();
    match polygons.len() {
        0 => Err(SurfaceError::EmptySurface),
        1 => Ok(Geometry::Polygon(polygons.remove(0))),
        _ => Ok(Geometry::MultiPolygon(MultiPolygon::new(polygons))),
    }
}

/// Chaîne les arcs bout à bout. Retourne (contours fermés, chaînes ouvertes).
///
/// Ne sert qu'à vérifier que la frontière se referme et à décrire l'anomalie
/// sinon : l'appariement des arcs aux sommets multiples est arbitraire, les
/// anneaux sont construits par [`Graph`].
fn chain_arcs(arcs: &[(&str, &[Coord])]) -> (Vec<Vec<Coord>>, Vec<Vec<Coord>>) {
    let mut closed = Vec::new();
    let mut open = Vec::new();

    // Extrémité → arcs qui y aboutissent
    let mut by_endpoint: HashMap<CoordKey, Vec<usize>> = HashMap::new();
    let mut used = vec![false; arcs.len()];

    for (i, (_, coords)) in arcs.iter().enumerate() {
        let (first, last) = (key(coords[0]), key(coords[coords.len() - 1]));
        if first == last {
            // Arc qui boucle sur lui-même : contour à lui seul
            used[i] = true;
            closed.push(coords.to_vec());
        } else {
            by_endpoint.entry(first).or_default().push(i);
            by_endpoint.entry(last).or_default().push(i);
        }
    }

    for start in 0..arcs.len() {
        if used[start] {
            continue;
        }
        used[start] = true;
        let mut chain: Vec<Coord> = arcs[start].1.to_vec();
        let origin = key(chain[0]);

        loop {
            let tail = key(chain[chain.len() - 1]);
            if tail == origin {
                break;
            }
            let next = by_endpoint
                .get(&tail)
                .and_then(|candidates| candidates.iter().copied().find(|&j| !used[j]));
            let Some(j) = next else { break };
            used[j] = true;

            let coords = arcs[j].1;
            if key(coords[0]) == tail {
                chain.extend_from_slice(&coords[1..]);
            } else {
                chain.extend(coords[..coords.len() - 1].iter().rev());
            }
        }

        if key(chain[0]) == key(chain[chain.len() - 1]) {
            closed.push(chain);
        } else {
            open.push(chain);
        }
    }

    (closed, open)
}

/// Découpe un contour fermé en anneaux simples (aucun sommet répété).
///
/// Supprime au passage les points doublés et les allers-retours de surface nulle.
fn split_simple_rings(contour: Vec<Coord>) -> Vec<Vec<Coord>> {
    let mut rings = Vec::new();
    let mut stack: Vec<Coord> = Vec::with_capacity(contour.len());
    let mut position: HashMap<CoordKey, usize> = HashMap::with_capacity(contour.len());

    for point in contour {
        let k = key(point);
        if let Some(&index) = position.get(&k) {
            // On revient sur un sommet déjà visité : la boucle est un anneau
            let mut ring = stack.split_off(index);
            for c in &ring[1..] {
                position.remove(&key(*c));
            }
            ring.push(point);
            if ring.len() >= 4 && signed_area(&ring) != 0.0 {
                rings.push(ring);
            }
            stack.push(point);
        } else {
            position.insert(k, stack.len());
            stack.push(point);
        }
    }

    rings
}

/// Aire signée d'un anneau fermé (positive en sens anti-horaire)
fn signed_area(ring: &[Coord]) -> f64 {
    // Translation à l'origine du premier point pour préserver la précision
    let o = ring[0];
    let mut sum = 0.0;
    for w in ring.windows(2) {
        sum += (w[0].x - o.x) * (w[1].y - o.y) - (w[1].x - o.x) * (w[0].y - o.y);
    }
    sum / 2.0
}

/// Met un anneau fermé en forme canonique : sens imposé, départ au plus petit sommet
fn canonical_ring(mut ring: Vec<Coord>, counter_clockwise: bool) -> Vec<Coord> {
    if (signed_area(&ring) > 0.0) != counter_clockwise {
        ring.reverse();
    }
    ring.pop(); // retire le point de fermeture
    let start = ring
        .iter()
        .enumerate()
        .min_by(|a, b| cmp_coord(a.1, b.1))
        .map(|(i, _)| i)
        .unwrap_or(0);
    ring.rotate_left(start);
    ring.push(ring[0]);
    ring
}

/// Graphe planaire des segments de frontière d'une surface.
///
/// Chaque segment porte deux demi-segments, un par sens. Le demi-segment `h`
/// part du sommet `origin[h]` ; ceux d'un même sommet sont consécutifs et triés
/// par angle croissant.
struct Graph {
    /// Sommets, triés
    coords: Vec<Coord>,
    /// Voisins de chaque sommet, par angle croissant
    adjacency: Vec<Vec<usize>>,
    /// Indice du premier demi-segment partant de chaque sommet
    offsets: Vec<usize>,
    /// Sommet de départ de chaque demi-segment
    origin: Vec<usize>,
}

/// Contour d'une face du graphe, parcouru en la gardant à gauche
struct Cycle {
    /// Demi-segments, dans l'ordre du parcours
    half_edges: Vec<usize>,
    /// Aire signée : positive pour le contour extérieur d'une face bornée,
    /// négative pour le pourtour d'un ensemble connexe vu de l'extérieur
    area: f64,
    /// Ensemble connexe (sommets reliés entre eux) auquel appartient le contour
    component: usize,
}

impl Graph {
    fn new(arcs: &[(&str, &[Coord])]) -> Self {
        // `+ 0.0` normalise -0.0 en +0.0
        let normalized = |c: &Coord| Coord {
            x: c.x + 0.0,
            y: c.y + 0.0,
        };
        let mut coords: Vec<Coord> = arcs
            .iter()
            .flat_map(|(_, coords)| coords.iter().map(normalized))
            .collect();
        coords.sort_by(cmp_coord);
        coords.dedup_by(|a, b| key(*a) == key(*b));
        let index: HashMap<CoordKey, usize> = coords
            .iter()
            .enumerate()
            .map(|(i, c)| (key(*c), i))
            .collect();

        // Un segment parcouru un nombre pair de fois (aller-retour, tronçon
        // commun à deux arcs) ne borde rien
        let mut segments: HashMap<(usize, usize), bool> = HashMap::new();
        for (_, arc) in arcs {
            for pair in arc.windows(2) {
                let (a, b) = (index[&key(pair[0])], index[&key(pair[1])]);
                if a != b {
                    *segments.entry((a.min(b), a.max(b))).or_default() ^= true;
                }
            }
        }

        let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); coords.len()];
        for ((a, b), odd) in segments {
            if odd {
                adjacency[a].push(b);
                adjacency[b].push(a);
            }
        }
        for (vertex, neighbours) in adjacency.iter_mut().enumerate() {
            let o = coords[vertex];
            let angle = |n: usize| (coords[n].y - o.y).atan2(coords[n].x - o.x);
            neighbours.sort_by(|&a, &b| angle(a).total_cmp(&angle(b)).then(a.cmp(&b)));
        }

        let mut offsets = Vec::with_capacity(coords.len());
        let mut origin = Vec::new();
        for (vertex, neighbours) in adjacency.iter().enumerate() {
            offsets.push(origin.len());
            origin.extend(std::iter::repeat_n(vertex, neighbours.len()));
        }

        Self {
            coords,
            adjacency,
            offsets,
            origin,
        }
    }

    fn target(&self, half_edge: usize) -> usize {
        let from = self.origin[half_edge];
        self.adjacency[from][half_edge - self.offsets[from]]
    }

    /// Demi-segment de sens opposé
    fn twin(&self, half_edge: usize) -> usize {
        let (from, to) = (self.origin[half_edge], self.target(half_edge));
        let slot = self.adjacency[to]
            .iter()
            .position(|&n| n == from)
            .expect("segment présent à ses deux extrémités");
        self.offsets[to] + slot
    }

    /// Demi-segment suivant le long de la face située à gauche : au sommet
    /// d'arrivée, le premier rencontré en tournant dans le sens horaire depuis
    /// celui par lequel on arrive.
    fn next(&self, half_edge: usize) -> usize {
        let to = self.target(half_edge);
        let degree = self.adjacency[to].len();
        let slot = self.twin(half_edge) - self.offsets[to];
        self.offsets[to] + (slot + degree - 1) % degree
    }

    /// Sommets d'un contour, fermé (le premier est répété à la fin)
    fn walk(&self, half_edges: &[usize]) -> Vec<Coord> {
        let mut walk: Vec<Coord> = half_edges
            .iter()
            .map(|&h| self.coords[self.origin[h]])
            .collect();
        walk.push(walk[0]);
        walk
    }

    /// Ensemble connexe de chaque sommet
    fn components(&self) -> Vec<usize> {
        let mut component = vec![usize::MAX; self.coords.len()];
        let mut count = 0;
        for start in 0..self.coords.len() {
            if component[start] != usize::MAX {
                continue;
            }
            component[start] = count;
            let mut stack = vec![start];
            while let Some(vertex) = stack.pop() {
                for &n in &self.adjacency[vertex] {
                    if component[n] == usize::MAX {
                        component[n] = count;
                        stack.push(n);
                    }
                }
            }
            count += 1;
        }
        component
    }

    /// Polygones (enveloppe + trous) de la surface, normalisés et triés
    fn polygons(&self) -> Vec<Polygon> {
        // Contours de toutes les faces
        let component = self.components();
        let mut cycle_of = vec![usize::MAX; self.origin.len()];
        let mut cycles: Vec<Cycle> = Vec::new();
        for start in 0..self.origin.len() {
            if cycle_of[start] != usize::MAX {
                continue;
            }
            let mut half_edges = Vec::new();
            let mut h = start;
            while cycle_of[h] == usize::MAX {
                cycle_of[h] = cycles.len();
                half_edges.push(h);
                h = self.next(h);
            }
            cycles.push(Cycle {
                area: signed_area(&self.walk(&half_edges)),
                component: component[self.origin[start]],
                half_edges,
            });
        }

        // Pourtour de chaque ensemble connexe : son contour d'aire la plus négative
        let components = component.iter().max().map_or(0, |max| max + 1);
        let mut outer: Vec<Option<usize>> = vec![None; components];
        for (i, cycle) in cycles.iter().enumerate() {
            let slot = &mut outer[cycle.component];
            if slot.is_none_or(|o| cycle.area < cycles[o].area) {
                *slot = Some(i);
            }
        }
        // Du plus étendu au moins étendu : un ensemble ne peut être entouré que
        // par une face d'un ensemble plus étendu
        let mut order: Vec<usize> = outer.iter().flatten().copied().collect();
        order.sort_by(|&a, &b| cycles[a].area.total_cmp(&cycles[b].area).then(a.cmp(&b)));

        // Classement des faces : `Some(true)` = intérieur de la surface
        let mut interior: Vec<Option<bool>> = vec![None; cycles.len()];
        // Face intérieure → pourtours des ensembles qu'elle entoure (ses trous)
        let mut nested: HashMap<usize, Vec<usize>> = HashMap::new();
        for &outer_cycle in &order {
            // Plus petite face déjà classée qui entoure cet ensemble
            let probe = self.coords[self.origin[cycles[outer_cycle].half_edges[0]]];
            let container = cycles
                .iter()
                .enumerate()
                .filter(|(i, c)| {
                    c.area > 0.0
                        && c.component != cycles[outer_cycle].component
                        && interior[*i].is_some()
                        && point_in_walk(probe, &self.walk(&c.half_edges))
                })
                .min_by(|a, b| a.1.area.total_cmp(&b.1.area).then(a.0.cmp(&b.0)))
                .map(|(i, _)| i);
            let surrounded_by_interior = container.is_some_and(|c| interior[c] == Some(true));
            if let (Some(container), true) = (container, surrounded_by_interior) {
                nested.entry(container).or_default().push(outer_cycle);
            }

            // Chaque segment sépare l'intérieur de l'extérieur : de proche en
            // proche à partir de ce qui entoure l'ensemble
            interior[outer_cycle] = Some(surrounded_by_interior);
            let mut stack = vec![outer_cycle];
            while let Some(cycle) = stack.pop() {
                let side = interior[cycle].expect("contour classé avant d'être empilé");
                for &h in &cycles[cycle].half_edges {
                    let neighbour = cycle_of[self.twin(h)];
                    if interior[neighbour].is_none() {
                        interior[neighbour] = Some(!side);
                        stack.push(neighbour);
                    }
                }
            }
        }

        // Une face intérieure bornée = un polygone
        let mut polygons: Vec<(Vec<Coord>, Vec<Vec<Coord>>)> = Vec::new();
        for (i, cycle) in cycles.iter().enumerate() {
            if cycle.area <= 0.0 || interior[i] != Some(true) {
                continue;
            }
            // Le contour de la face repasse par un même sommet quand un trou
            // touche l'enveloppe : l'anneau le plus grand est l'enveloppe
            let mut rings = split_simple_rings(self.walk(&cycle.half_edges));
            let Some(shell) = (0..rings.len()).max_by(|&a, &b| {
                signed_area(&rings[a])
                    .abs()
                    .total_cmp(&signed_area(&rings[b]).abs())
            }) else {
                continue;
            };
            let shell = canonical_ring(rings.swap_remove(shell), true);
            for hole in nested.get(&i).into_iter().flatten() {
                rings.extend(split_simple_rings(self.walk(&cycles[*hole].half_edges)));
            }
            let mut holes: Vec<Vec<Coord>> = rings
                .into_iter()
                .map(|ring| canonical_ring(ring, false))
                .collect();
            holes.sort_by(|a, b| cmp_ring(a, b));
            polygons.push((shell, holes));
        }
        polygons.sort_by(|a, b| cmp_ring(&a.0, &b.0));

        polygons
            .into_iter()
            .map(|(shell, holes)| {
                Polygon::new(
                    LineString::new(shell),
                    holes.into_iter().map(LineString::new).collect(),
                )
            })
            .collect()
    }
}

/// Un point est-il entouré par un contour fermé ? (nombre de croisements d'une
/// demi-droite, pair = dehors). Le point n'appartient pas au contour : il vient
/// d'un autre ensemble connexe, qui ne partage aucun sommet avec lui.
fn point_in_walk(p: Coord, walk: &[Coord]) -> bool {
    let mut inside = false;
    for w in walk.windows(2) {
        let (a, b) = (w[0], w[1]);
        if (a.y > p.y) != (b.y > p.y) {
            let x_at = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
            if p.x < x_at {
                inside = !inside;
            }
        }
    }
    inside
}

fn cmp_ring(a: &[Coord], b: &[Coord]) -> Ordering {
    for (ca, cb) in a.iter().zip(b.iter()) {
        let ord = cmp_coord(ca, cb);
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

/// Construit une ligne (ou multi-ligne) à partir d'arcs, dans l'ordre donné
pub fn build_lines(arcs: &[&[Coord]]) -> Option<Geometry> {
    let mut lines: Vec<LineString> = arcs
        .iter()
        .map(|coords| dedup_consecutive(coords))
        .filter(|coords| coords.len() >= 2)
        .map(LineString::new)
        .collect();
    match lines.len() {
        0 => None,
        1 => Some(Geometry::LineString(lines.remove(0))),
        _ => Some(Geometry::MultiLineString(MultiLineString::new(lines))),
    }
}

fn dedup_consecutive(coords: &[Coord]) -> Vec<Coord> {
    let mut out: Vec<Coord> = Vec::with_capacity(coords.len());
    for c in coords {
        if out.last().map(|l| key(*l)) != Some(key(*c)) {
            out.push(*c);
        }
    }
    out
}

/// Centre d'un tracé qui n'a pas pu devenir une géométrie : barycentre des
/// segments pondéré par leur longueur, à défaut moyenne des points.
///
/// Sert uniquement à situer un objet dont le contour est inexploitable. Le
/// résultat est arrondi au millimètre pour ne pas dépendre de l'ordre des arcs.
pub fn trace_center(lines: &[&[Coord]], points: &[&[Coord]]) -> Option<Coord> {
    let (mut x, mut y, mut length) = (0.0, 0.0, 0.0);
    for line in lines {
        for pair in line.windows(2) {
            let l = (pair[1].x - pair[0].x).hypot(pair[1].y - pair[0].y);
            x += l * (pair[0].x + pair[1].x) / 2.0;
            y += l * (pair[0].y + pair[1].y) / 2.0;
            length += l;
        }
    }
    if length <= 0.0 {
        // Tracé réduit à des points confondus ou isolés
        (x, y, length) = (0.0, 0.0, 0.0);
        for c in lines.iter().chain(points).flat_map(|coords| coords.iter()) {
            x += c.x;
            y += c.y;
            length += 1.0;
        }
    }
    if length <= 0.0 {
        return None;
    }
    let round = |v: f64| (v / length * 1000.0).round() / 1000.0;
    let center = Coord {
        x: round(x),
        y: round(y),
    };
    (center.x.is_finite() && center.y.is_finite()).then_some(center)
}

/// Construit un point (ou multi-point) à partir de nœuds, dans l'ordre donné
pub fn build_points(nodes: &[&[Coord]]) -> Option<Geometry> {
    let mut points: Vec<Point> = nodes
        .iter()
        .filter_map(|coords| coords.first())
        .map(|c| Point::new(c.x, c.y))
        .collect();
    match points.len() {
        0 => None,
        1 => Some(Geometry::Point(points.remove(0))),
        _ => Some(Geometry::MultiPoint(MultiPoint::new(points))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(x: f64, y: f64) -> Coord {
        Coord { x, y }
    }

    fn surface(arcs: &[(&str, Vec<Coord>)]) -> Result<Geometry, SurfaceError> {
        let refs: Vec<(&str, &[Coord])> = arcs.iter().map(|(id, v)| (*id, v.as_slice())).collect();
        build_surface(&refs)
    }

    fn square_arcs() -> Vec<(&'static str, Vec<Coord>)> {
        vec![
            ("a", vec![c(0.0, 0.0), c(4.0, 0.0)]),
            ("b", vec![c(4.0, 0.0), c(4.0, 4.0)]),
            ("c", vec![c(0.0, 4.0), c(4.0, 4.0)]), // sens inversé
            ("d", vec![c(0.0, 4.0), c(0.0, 0.0)]),
        ]
    }

    #[test]
    fn square_is_canonical() {
        let Geometry::Polygon(p) = surface(&square_arcs()).unwrap() else {
            panic!("polygone attendu")
        };
        assert_eq!(
            p.exterior().0,
            vec![
                c(0.0, 0.0),
                c(4.0, 0.0),
                c(4.0, 4.0),
                c(0.0, 4.0),
                c(0.0, 0.0)
            ]
        );
        assert!(p.interiors().is_empty());
    }

    #[test]
    fn result_does_not_depend_on_arc_order_or_direction() {
        let reference = surface(&square_arcs()).unwrap();
        let mut arcs = square_arcs();
        arcs.reverse();
        for (i, arc) in arcs.iter_mut().enumerate() {
            arc.0 = ["z", "y", "x", "w"][i];
            arc.1.reverse();
        }
        assert_eq!(surface(&arcs).unwrap(), reference);
    }

    #[test]
    fn hole_is_detected_and_clockwise() {
        let mut arcs = square_arcs();
        arcs.push((
            "hole",
            vec![
                c(1.0, 1.0),
                c(2.0, 1.0),
                c(2.0, 2.0),
                c(1.0, 2.0),
                c(1.0, 1.0),
            ],
        ));
        let Geometry::Polygon(p) = surface(&arcs).unwrap() else {
            panic!("polygone attendu")
        };
        assert_eq!(p.interiors().len(), 1);
        assert!(signed_area(&p.exterior().0) > 0.0);
        assert!(signed_area(&p.interiors()[0].0) < 0.0);
        assert_eq!(p.interiors()[0].0[0], c(1.0, 1.0));
    }

    #[test]
    fn island_inside_hole_is_a_second_polygon() {
        let mut arcs = square_arcs();
        arcs.push((
            "hole",
            vec![
                c(1.0, 1.0),
                c(3.0, 1.0),
                c(3.0, 3.0),
                c(1.0, 3.0),
                c(1.0, 1.0),
            ],
        ));
        arcs.push((
            "island",
            vec![
                c(1.5, 1.5),
                c(2.5, 1.5),
                c(2.5, 2.5),
                c(1.5, 2.5),
                c(1.5, 1.5),
            ],
        ));
        let Geometry::MultiPolygon(mp) = surface(&arcs).unwrap() else {
            panic!("multipolygone attendu")
        };
        assert_eq!(mp.0.len(), 2);
        assert_eq!(mp.0[0].interiors().len(), 1);
        assert!(mp.0[1].interiors().is_empty());
    }

    #[test]
    fn hole_touching_shell_is_split_into_shell_and_hole() {
        // Contour unique qui passe deux fois par (0,0) : enveloppe + trou tangent
        let arcs = vec![(
            "a",
            vec![
                c(0.0, 0.0),
                c(4.0, 0.0),
                c(4.0, 4.0),
                c(0.0, 4.0),
                c(0.0, 0.0),
                c(1.0, 2.0),
                c(2.0, 1.0),
                c(0.0, 0.0),
            ],
        )];
        let Geometry::Polygon(p) = surface(&arcs).unwrap() else {
            panic!("polygone attendu")
        };
        assert_eq!(p.exterior().0.len(), 5);
        assert_eq!(p.interiors().len(), 1);
        assert_eq!(p.interiors()[0].0.len(), 4);
    }

    #[test]
    fn two_lobes_touching_at_a_point_are_two_polygons() {
        let arcs = vec![
            (
                "a",
                vec![c(0.0, 0.0), c(-2.0, 0.0), c(-2.0, 2.0), c(0.0, 0.0)],
            ),
            (
                "b",
                vec![c(0.0, 0.0), c(2.0, 0.0), c(2.0, -2.0), c(0.0, 0.0)],
            ),
        ];
        let Geometry::MultiPolygon(mp) = surface(&arcs).unwrap() else {
            panic!("multipolygone attendu")
        };
        assert_eq!(mp.0.len(), 2);
    }

    /// Quatre arcs entre les deux mêmes sommets : deux croissants séparés par
    /// une lentille vide. L'appariement des arcs ne doit dépendre ni de leurs
    /// identifiants ni de leur sens.
    #[test]
    fn rings_touching_at_two_vertices_do_not_depend_on_arc_identifiers() {
        let (p, q) = (c(0.0, 0.0), c(10.0, 0.0));
        let lines = [
            vec![p, c(5.0, 4.0), q],
            vec![p, c(5.0, 2.0), q],
            vec![p, c(5.0, -2.0), q],
            vec![p, c(5.0, -4.0), q],
        ];
        let expected = surface(&[
            ("1", lines[0].clone()),
            ("2", lines[1].clone()),
            ("3", lines[2].clone()),
            ("4", lines[3].clone()),
        ])
        .unwrap();
        let Geometry::MultiPolygon(parts) = &expected else {
            panic!("deux polygones attendus")
        };
        assert_eq!(parts.0.len(), 2);
        for part in &parts.0 {
            assert!(part.interiors().is_empty());
            assert!((signed_area(&part.exterior().0) - 10.0).abs() < 1e-12);
        }

        for ids in [
            ["1", "3", "2", "4"],
            ["1", "4", "2", "3"],
            ["4", "3", "2", "1"],
            ["2", "4", "1", "3"],
        ] {
            for reversed in 0..16 {
                let arcs: Vec<(&str, Vec<Coord>)> = (0..4)
                    .map(|i| {
                        let mut line = lines[i].clone();
                        if reversed & (1 << i) != 0 {
                            line.reverse();
                        }
                        (ids[i], line)
                    })
                    .collect();
                assert_eq!(surface(&arcs).unwrap(), expected, "{ids:?} {reversed:04b}");
            }
        }
    }

    /// Un trou qui touche l'enveloppe en deux sommets coupe la surface en deux
    #[test]
    fn hole_touching_shell_twice_gives_two_polygons() {
        // Carré 0..4 ; trou en losange dont deux pointes touchent les côtés gauche et droit
        let arcs = [
            (
                "bas",
                vec![c(0.0, 2.0), c(0.0, 0.0), c(4.0, 0.0), c(4.0, 2.0)],
            ),
            (
                "haut",
                vec![c(4.0, 2.0), c(4.0, 4.0), c(0.0, 4.0), c(0.0, 2.0)],
            ),
            ("trou_bas", vec![c(0.0, 2.0), c(2.0, 1.0), c(4.0, 2.0)]),
            ("trou_haut", vec![c(4.0, 2.0), c(2.0, 3.0), c(0.0, 2.0)]),
        ];
        let Geometry::MultiPolygon(parts) = surface(&arcs).unwrap() else {
            panic!("deux polygones attendus")
        };
        assert_eq!(parts.0.len(), 2);
        for part in &parts.0 {
            assert!(part.interiors().is_empty());
            assert!((signed_area(&part.exterior().0) - 6.0).abs() < 1e-12);
        }
    }

    /// Coordonnées Lambert 93 : un trou dont tous les sommets sont sur
    /// l'enveloppe reste un trou, sans dépendre d'un test d'alignement exact
    #[test]
    fn hole_sharing_all_its_vertices_with_the_shell() {
        let o = c(878_742.89, 6_666_481.24);
        let at = |dx: f64, dy: f64| c(o.x + dx, o.y + dy);
        // Hexagone ; trou triangulaire sur trois de ses sommets
        let hexagon = [
            at(0.0, 0.0),
            at(31.37, -17.93),
            at(62.11, 0.41),
            at(61.73, 35.19),
            at(30.59, 53.07),
            at(-0.43, 34.83),
        ];
        let mut arcs: Vec<(String, Vec<Coord>)> = (0..6)
            .map(|i| (format!("h{i}"), vec![hexagon[i], hexagon[(i + 1) % 6]]))
            .collect();
        for (i, (a, b)) in [(0, 2), (2, 4), (4, 0)].into_iter().enumerate() {
            arcs.push((format!("t{i}"), vec![hexagon[a], hexagon[b]]));
        }
        let borrowed: Vec<(&str, &[Coord])> = arcs
            .iter()
            .map(|(id, coords)| (id.as_str(), coords.as_slice()))
            .collect();
        // Trois triangles de coin, le triangle central est vide
        let Geometry::MultiPolygon(parts) = build_surface(&borrowed).unwrap() else {
            panic!("trois polygones attendus")
        };
        assert_eq!(parts.0.len(), 3);
        assert!(parts
            .0
            .iter()
            .all(|p| p.interiors().is_empty() && p.exterior().0.len() == 4));
    }

    #[test]
    fn shared_arc_between_two_faces_is_dissolved() {
        // Deux carrés adjacents partageant l'arc "m" : il apparaît deux fois
        let arcs = vec![
            (
                "l",
                vec![c(1.0, 0.0), c(0.0, 0.0), c(0.0, 1.0), c(1.0, 1.0)],
            ),
            ("m", vec![c(1.0, 0.0), c(1.0, 1.0)]),
            ("m", vec![c(1.0, 0.0), c(1.0, 1.0)]),
            (
                "r",
                vec![c(1.0, 0.0), c(2.0, 0.0), c(2.0, 1.0), c(1.0, 1.0)],
            ),
        ];
        let Geometry::Polygon(p) = surface(&arcs).unwrap() else {
            panic!("polygone attendu")
        };
        assert_eq!(p.exterior().0.len(), 7);
        assert!((signed_area(&p.exterior().0) - 2.0).abs() < 1e-12);
    }

    #[test]
    fn dangling_arc_and_spike_are_ignored() {
        let mut arcs = square_arcs();
        // Arc pendant cité à gauche et à droite de la même face
        arcs.push(("dangle", vec![c(0.0, 0.0), c(1.0, 1.0)]));
        arcs.push(("dangle", vec![c(0.0, 0.0), c(1.0, 1.0)]));
        // Aller-retour dans un arc de contour
        arcs[0].1 = vec![
            c(0.0, 0.0),
            c(2.0, 0.0),
            c(2.0, -1.0),
            c(2.0, 0.0),
            c(4.0, 0.0),
        ];
        let Geometry::Polygon(p) = surface(&arcs).unwrap() else {
            panic!("polygone attendu")
        };
        assert_eq!(p.exterior().0.len(), 6);
        assert!((signed_area(&p.exterior().0) - 16.0).abs() < 1e-12);
    }

    #[test]
    fn unclosed_boundary_is_an_error_not_a_guess() {
        let mut arcs = square_arcs();
        arcs.pop();
        assert!(matches!(
            surface(&arcs),
            Err(SurfaceError::UnclosedBoundary { open_chains: 1, .. })
        ));
        assert_eq!(surface(&[]), Err(SurfaceError::NoBoundary));
    }

    #[test]
    fn trace_center_locates_an_unusable_outline() {
        let c = |x: f64, y: f64| Coord { x, y };
        // Aller-retour entre deux points : le milieu du segment
        let back_and_forth = [
            c(988591.48, 6732010.82),
            c(988592.12, 6732011.41),
            c(988591.48, 6732010.82),
        ];
        assert_eq!(
            trace_center(&[&back_and_forth], &[]),
            Some(c(988591.8, 6732011.115))
        );
        // Pondération par la longueur, indépendante de l'ordre et du sens des arcs
        let long = [c(0.0, 0.0), c(30.0, 0.0)];
        let short = [c(30.0, 10.0), c(30.0, 0.0)];
        let expected = Some(c(18.75, 1.25));
        assert_eq!(trace_center(&[&long, &short], &[]), expected);
        assert_eq!(trace_center(&[&short, &long], &[]), expected);
        // Points confondus ou isolés : leur moyenne
        assert_eq!(
            trace_center(&[&[c(5.0, 5.0), c(5.0, 5.0)]], &[]),
            Some(c(5.0, 5.0))
        );
        assert_eq!(
            trace_center(&[], &[&[c(1.0, 2.0)], &[c(3.0, 4.0)]]),
            Some(c(2.0, 3.0))
        );
        // Aucune coordonnée : aucune position
        assert_eq!(trace_center(&[], &[]), None);
        assert_eq!(trace_center(&[&[]], &[&[]]), None);
    }

    #[test]
    fn lines_and_points() {
        let a = [c(0.0, 0.0), c(0.0, 0.0), c(1.0, 1.0)];
        let b = [c(1.0, 1.0), c(2.0, 2.0)];
        assert!(matches!(
            build_lines(&[&a]),
            Some(Geometry::LineString(ls)) if ls.0.len() == 2
        ));
        assert!(matches!(
            build_lines(&[&a, &b]),
            Some(Geometry::MultiLineString(m)) if m.0.len() == 2
        ));
        assert!(build_lines(&[&a[..1]]).is_none());
        assert!(matches!(build_points(&[&a]), Some(Geometry::Point(_))));
        assert!(matches!(
            build_points(&[&a, &b]),
            Some(Geometry::MultiPoint(m)) if m.0.len() == 2
        ));
    }
}
