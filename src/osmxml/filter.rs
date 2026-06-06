use geo::{Coord, Geometry, Intersects, MapCoords, MultiPolygon, point};
use geos::{self, Geom};
use std::collections::HashSet;
use std::error::Error;
use std::io;

use crate::osm::{self, Action, Member, Node, Relation, Way};
use crate::osm::{OsmReader, OsmUpdate, OsmWriter};
use crate::osmbin;
use crate::osmgeom;
use crate::osmxml::OsmXml;

struct PolyInfo {
    poly: MultiPolygon<i64>,
    nodes_seen_in_poly: HashSet<u64>,
    ways_seen_in_poly: HashSet<u64>,
    relations_seen_in_poly: HashSet<u64>,
}

pub struct OsmXmlFilter<T>
where
    T: OsmReader,
{
    xmlwriter: OsmXml,
    reader: T,
    poly: PolyInfo,
    poly_buffered: PolyInfo,
}

fn convert_multipolygon_i64_to_f64(poly: &MultiPolygon<i64>) -> MultiPolygon<f64> {
    #[allow(clippy::cast_possible_truncation)]
    poly.map_coords(|Coord { x, y }| Coord {
        x: osm::decimicro_to_coord(x as i32),
        y: osm::decimicro_to_coord(y as i32),
    })
}
fn convert_multipolygon_f64_to_i64(poly: &MultiPolygon<f64>) -> MultiPolygon<i64> {
    poly.map_coords(|Coord { x, y }| Coord {
        x: i64::from(osm::coord_to_decimicro(x)),
        y: i64::from(osm::coord_to_decimicro(y)),
    })
}

fn buffer_polygon(mp: &MultiPolygon<i64>) -> MultiPolygon<i64> {
    let poly_buffered = convert_multipolygon_i64_to_f64(mp);
    let geos_poly_buffered: geos::Geometry = (&poly_buffered).try_into().unwrap();
    let geos_poly_buffered = geos_poly_buffered.buffer(0.1, 8).unwrap();
    let geom_buffered: Geometry = (&geos_poly_buffered).try_into().unwrap();

    let poly_buffered = match geom_buffered {
        Geometry::Polygon(p) => MultiPolygon::new(vec![p]),
        Geometry::MultiPolygon(mp) => mp,
        g => panic!("Unexpected object returned by GEOS: {g:?}"),
    };
    convert_multipolygon_f64_to_i64(&poly_buffered)
}

impl OsmXmlFilter<osmbin::OsmBin> {
    pub fn new_osmbin(
        filename: &str,
        dir_osmbin: &str,
        poly_file: &str,
    ) -> Result<OsmXmlFilter<osmbin::OsmBin>, Box<dyn Error>> {
        let poly = osmgeom::read_multipolygon(poly_file).unwrap().1;
        let poly_buffered = buffer_polygon(&poly.clone());

        Ok(OsmXmlFilter {
            xmlwriter: OsmXml::new(filename).unwrap(),
            reader: osmbin::OsmBin::new(dir_osmbin).unwrap(),
            poly: PolyInfo {
                poly,
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
            poly_buffered: PolyInfo {
                poly: poly_buffered,
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
        })
    }
}

impl<T> OsmXmlFilter<T>
where
    T: OsmReader,
{
    pub fn new_reader(
        filename: &str,
        reader: T,
        poly_file: &str,
    ) -> Result<OsmXmlFilter<T>, Box<dyn Error>> {
        let poly = osmgeom::read_multipolygon(poly_file).unwrap().1;
        let poly_buffered = buffer_polygon(&poly.clone());

        Ok(OsmXmlFilter {
            xmlwriter: OsmXml::new(filename).unwrap(),
            reader,
            poly: PolyInfo {
                poly,
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
            poly_buffered: PolyInfo {
                poly: poly_buffered,
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
        })
    }
}

impl PolyInfo {
    fn node_in_poly<T: OsmReader>(&mut self, reader: &mut T, id: u64) -> bool {
        if self.nodes_seen_in_poly.contains(&id) {
            return true;
        }
        let node = reader.read_node(id);
        if let Some(node) = node {
            let point = point!(x: i64::from(node.decimicro_lon), y: i64::from(node.decimicro_lat));
            if point.intersects(&self.poly) {
                self.nodes_seen_in_poly.insert(id);
                return true;
            }
        }
        false
    }
    fn nodes_in_poly<T: OsmReader>(&mut self, reader: &mut T, nodes: &[u64]) -> bool {
        nodes.iter().any(|n| self.node_in_poly(reader, *n))
    }
    fn way_in_poly<T: OsmReader>(&mut self, reader: &mut T, id: u64) -> bool {
        if self.ways_seen_in_poly.contains(&id) {
            return true;
        }
        let way = reader.read_way(id);
        #[allow(clippy::collapsible_if)]
        if let Some(way) = way {
            if self.nodes_in_poly(reader, &way.nodes) {
                self.ways_seen_in_poly.insert(id);
                return true;
            }
        }
        false
    }
    fn members_in_poly<T: OsmReader>(
        &mut self,
        reader: &mut T,
        members: &[Member],
        prev_relations: &[u64],
    ) -> bool {
        members.iter().any(|m| match m.type_.as_str() {
            "node" => self.node_in_poly(reader, m.ref_),
            "way" => self.way_in_poly(reader, m.ref_),
            "relation" => {
                if prev_relations.contains(&m.ref_) {
                    println!(
                        "Detected relation recursion on id={} - {:?}",
                        m.ref_, prev_relations
                    );
                    false
                } else {
                    let mut prev_relations = prev_relations.to_owned();
                    prev_relations.push(m.ref_);
                    self.relation_in_poly(reader, m.ref_, &prev_relations)
                }
            }
            _ => panic!("Unsupported relation member: {m:?}"),
        })
    }
    fn relation_in_poly<T: OsmReader>(
        &mut self,
        reader: &mut T,
        id: u64,
        prev_relations: &[u64],
    ) -> bool {
        if self.relations_seen_in_poly.contains(&id) {
            return true;
        }
        let relation = reader.read_relation(id);
        #[allow(clippy::collapsible_if)]
        if let Some(relation) = relation {
            if self.members_in_poly(reader, &relation.members, prev_relations) {
                self.relations_seen_in_poly.insert(id);
                return true;
            }
        }
        false
    }
}

impl<T> OsmWriter for OsmXmlFilter<T>
where
    T: OsmReader,
{
    fn write_node(&mut self, node: &mut Node) -> Result<(), io::Error> {
        self.xmlwriter.write_node(node)
    }
    fn write_way(&mut self, way: &mut Way) -> Result<(), io::Error> {
        self.xmlwriter.write_way(way)
    }
    fn write_relation(&mut self, relation: &mut Relation) -> Result<(), io::Error> {
        self.xmlwriter.write_relation(relation)
    }
    fn write_start(&mut self, change: bool) -> Result<(), Box<dyn Error>> {
        self.xmlwriter.write_start(change)
    }
    fn write_end(&mut self, change: bool) -> Result<(), Box<dyn Error>> {
        self.xmlwriter.write_end(change)
    }
}
impl<T> OsmUpdate for OsmXmlFilter<T>
where
    T: OsmReader,
{
    fn update_node(&mut self, node: &mut Node, action: &Action) -> Result<(), io::Error> {
        let point = point!(x: i64::from(node.decimicro_lon), y: i64::from(node.decimicro_lat));
        let in_poly_buffered = point.intersects(&self.poly_buffered.poly)
            || self.poly_buffered.node_in_poly(&mut self.reader, node.id);
        if in_poly_buffered {
            if point.intersects(&self.poly.poly) {
                self.poly.nodes_seen_in_poly.insert(node.id);
                self.poly_buffered.nodes_seen_in_poly.insert(node.id);
                self.xmlwriter.write_action_start(action);
                self.write_node(node)?;
            } else {
                self.poly_buffered.nodes_seen_in_poly.insert(node.id);
                self.xmlwriter.write_action_start(&Action::Delete());
                self.write_node(node)?;
            }
        }
        Ok(())
    }
    fn update_way(&mut self, way: &mut Way, action: &Action) -> Result<(), io::Error> {
        let inside_bbox = if let Some(bbox) = &way.bbox {
            let bbox = osmgeom::bounding_box_to_polygon(bbox);
            bbox.intersects(&self.poly_buffered.poly)
        } else {
            false
        };
        if inside_bbox {
            if self.poly.nodes_in_poly(&mut self.reader, &way.nodes) {
                self.poly.ways_seen_in_poly.insert(way.id);
                self.poly_buffered.ways_seen_in_poly.insert(way.id);
                self.xmlwriter.write_action_start(action);
                self.write_way(way)?;
            } else if self
                .poly_buffered
                .nodes_in_poly(&mut self.reader, &way.nodes)
                || self.poly_buffered.way_in_poly(&mut self.reader, way.id)
            {
                self.poly_buffered.ways_seen_in_poly.insert(way.id);
                self.xmlwriter.write_action_start(&Action::Delete());
                self.write_way(way)?;
            }
        }
        Ok(())
    }
    fn update_relation(
        &mut self,
        relation: &mut Relation,
        action: &Action,
    ) -> Result<(), io::Error> {
        let inside_bbox = if let Some(bbox) = &relation.bbox {
            let bbox = osmgeom::bounding_box_to_polygon(bbox);
            bbox.intersects(&self.poly_buffered.poly)
        } else {
            false
        };
        if inside_bbox {
            if self
                .poly
                .members_in_poly(&mut self.reader, &relation.members, &[])
            {
                self.poly.relations_seen_in_poly.insert(relation.id);
                self.poly_buffered
                    .relations_seen_in_poly
                    .insert(relation.id);
                self.xmlwriter.write_action_start(action);
                self.write_relation(relation)?;
            } else if self
                .poly_buffered
                .members_in_poly(&mut self.reader, &relation.members, &[])
                || self
                    .poly_buffered
                    .relation_in_poly(&mut self.reader, relation.id, &[])
            {
                self.poly_buffered
                    .relations_seen_in_poly
                    .insert(relation.id);
                self.xmlwriter.write_action_start(&Action::Delete());
                self.write_relation(relation)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use tempfile;

    use crate::osm::{Member, OsmUpdate};

    #[derive(Debug, Default)]
    struct MockReader {
        num_read_nodes: usize,
        num_read_ways: usize,
        num_read_relations: usize,
        nodes: HashMap<u64, (Node, Action)>,
    }
    impl OsmReader for MockReader {
        fn read_node(&mut self, id: u64) -> Option<Node> {
            self.num_read_nodes += 1;
            self.nodes.get(&id).map(|n| n.0.clone())
        }
        fn read_way(&mut self, _id: u64) -> Option<Way> {
            self.num_read_ways += 1;
            None
        }
        fn read_relation(&mut self, id: u64) -> Option<Relation> {
            self.num_read_relations += 1;

            // Recursion between relations 7801 and 7802
            if id == 7802 {
                Some(Relation {
                    id,
                    members: vec![Member {
                        ref_: 7801,
                        role: String::from("subarea"),
                        type_: String::from("relation"),
                    }],
                    ..Default::default()
                })
            } else if id == 7801 {
                Some(Relation {
                    id,
                    members: vec![Member {
                        ref_: 7802,
                        role: String::from("subarea"),
                        type_: String::from("relation"),
                    }],
                    ..Default::default()
                })
            } else {
                None
            }
        }
    }
    impl OsmWriter for MockReader {
        fn write_node(&mut self, node: &mut Node) -> Result<(), io::Error> {
            self.nodes.insert(node.id, (node.clone(), Action::Create()));
            Ok(())
        }
        fn write_way(&mut self, _way: &mut Way) -> Result<(), io::Error> {
            Ok(())
        }
        fn write_relation(&mut self, _relation: &mut Relation) -> Result<(), io::Error> {
            Ok(())
        }
    }
    impl OsmUpdate for MockReader {
        fn update_node(&mut self, node: &mut Node, action: &Action) -> Result<(), io::Error> {
            self.nodes.insert(node.id, (node.clone(), action.clone()));
            Ok(())
        }
        fn update_way(&mut self, _way: &mut Way, _action: &Action) -> Result<(), io::Error> {
            Ok(())
        }
        fn update_relation(
            &mut self,
            _relation: &mut Relation,
            _action: &Action,
        ) -> Result<(), io::Error> {
            Ok(())
        }
    }

    fn new_mockreader_with_poly(
        filename: &str,
        reader: MockReader,
        poly: &MultiPolygon<i64>,
    ) -> OsmXmlFilter<MockReader> {
        let poly_buffered = buffer_polygon(&poly.clone());
        OsmXmlFilter {
            xmlwriter: OsmXml::new(filename).unwrap(),
            reader,
            poly: PolyInfo {
                poly: poly.clone(),
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
            poly_buffered: PolyInfo {
                poly: poly_buffered,
                nodes_seen_in_poly: HashSet::new(),
                ways_seen_in_poly: HashSet::new(),
                relations_seen_in_poly: HashSet::new(),
            },
        }
    }
    fn new_mockreader(
        filename: &str,
        reader: MockReader,
        poly_file: &str,
    ) -> OsmXmlFilter<MockReader> {
        let poly = osmgeom::read_multipolygon(poly_file).unwrap().1;
        new_mockreader_with_poly(filename, reader, &poly)
    }

    #[test]
    fn saint_barthelemy() {
        let reader = MockReader {
            ..Default::default()
        };
        let src = String::from("tests/resources/saint_barthelemy.bbox.osc.gz");
        let poly = String::from("tests/resources/saint_barthelemy.poly");
        let dest = tempfile::NamedTempFile::new().unwrap();
        let mut osmxmlfilter = new_mockreader(dest.path().to_str().unwrap(), reader, &poly);
        osmxmlfilter.update(&src).unwrap();

        assert_eq!(50, osmxmlfilter.reader.num_read_nodes);
        assert_eq!(7, osmxmlfilter.reader.num_read_ways);
        assert_eq!(2, osmxmlfilter.reader.num_read_relations);
    }

    fn create_test_polygon() -> MultiPolygon<i64> {
        use geo::polygon;
        // Square from (9, 49) to (11, 51) in degrees
        let poly = polygon![
            (x: i64::from(osm::coord_to_decimicro(9.0)),  y: i64::from(osm::coord_to_decimicro(49.0))),
            (x: i64::from(osm::coord_to_decimicro(9.0)),  y: i64::from(osm::coord_to_decimicro(51.0))),
            (x: i64::from(osm::coord_to_decimicro(11.0)), y: i64::from(osm::coord_to_decimicro(51.0))),
            (x: i64::from(osm::coord_to_decimicro(11.0)), y: i64::from(osm::coord_to_decimicro(49.0))),
            (x: i64::from(osm::coord_to_decimicro(9.0)),  y: i64::from(osm::coord_to_decimicro(49.0))),
        ];
        MultiPolygon::new(vec![poly])
    }

    fn check_node_change(old_node: &mut Node, new_node: &mut Node) -> HashMap<u64, (Node, Action)> {
        let mut reader = MockReader::default();
        reader.write_node(old_node).unwrap();

        let poly = create_test_polygon();
        let dest = tempfile::NamedTempFile::with_suffix(".osm").unwrap();
        let dest_path = dest.path().to_str().unwrap();
        let mut osmxmlfilter = new_mockreader_with_poly(dest_path, reader, &poly);

        let action = if old_node.id == new_node.id {
            Action::Modify()
        } else {
            Action::Create()
        };

        osmxmlfilter.xmlwriter.write_start(true).unwrap();
        osmxmlfilter.update_node(new_node, &action).unwrap();
        osmxmlfilter.xmlwriter.write_end(true).unwrap();

        let mut reader = MockReader::default();
        reader.update(dest_path).unwrap();

        reader.nodes
    }

    #[test]
    fn test_node_new() {
        let mut old_node = Node {
            id: 1,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let mut new_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let nodes = check_node_change(&mut old_node, &mut new_node);

        assert_eq!(nodes.len(), 1);
        let node = nodes.values().next().unwrap();
        assert_eq!(node.1, Action::Create());
        assert_eq!(node.0, new_node);
    }

    #[test]
    fn test_node_stays_inside() {
        let mut old_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let mut new_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.5),
            decimicro_lon: osm::coord_to_decimicro(10.5),
            ..Default::default()
        };
        let nodes = check_node_change(&mut old_node, &mut new_node);

        assert_eq!(nodes.len(), 1);
        let node = nodes.values().next().unwrap();
        assert_eq!(node.1, Action::Modify());
        assert_eq!(node.0, new_node);
    }

    #[test]
    fn test_node_move_outside() {
        let mut old_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let mut new_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(12.0),
            ..Default::default()
        };
        let nodes = check_node_change(&mut old_node, &mut new_node);

        assert_eq!(nodes.len(), 1);
        let node = nodes.values().next().unwrap();
        assert_eq!(node.1, Action::Delete());
        assert_eq!(node.0, new_node);
    }

    #[test]
    fn test_node_move_inside() {
        let mut old_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(55.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let mut new_node = Node {
            id: 100,
            decimicro_lat: osm::coord_to_decimicro(50.0),
            decimicro_lon: osm::coord_to_decimicro(10.0),
            ..Default::default()
        };
        let nodes = check_node_change(&mut old_node, &mut new_node);

        assert_eq!(nodes.len(), 1);
        let node = nodes.values().next().unwrap();
        assert_eq!(node.1, Action::Modify());
        assert_eq!(node.0, new_node);
    }
}
