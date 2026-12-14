use std::{
    collections::{BTreeSet, VecDeque},
    sync::Arc,
};

use anyhow::{Result, bail};
use koharu_scene::{
    EntityId, FitsTo, FlowsIn, Geometry, Inside, Presents, RecognizedFrom, RelationSpec, Snapshot,
    TextLayout,
};
use serde::{Deserialize, Serialize};
use specta::Type;

use crate::Stage;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize, Type)]
pub struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    fn validate(self) -> Result<()> {
        if self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
        {
            Ok(())
        } else {
            bail!("region bounds must be finite and non-empty")
        }
    }

    pub(crate) fn intersects(self, geometry: &Geometry) -> bool {
        let Some((min_x, min_y, max_x, max_y)) = geometry_extents(geometry) else {
            return false;
        };
        min_x < self.x + self.width
            && max_x > self.x
            && min_y < self.y + self.height
            && max_y > self.y
    }
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize, Type)]
#[serde(tag = "scope", content = "value", rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Project,
    Pages(Vec<EntityId>),
    Region {
        page: EntityId,
        bounds: Bounds,
    },
    Entities(Vec<EntityId>),
}

#[derive(Clone, Debug)]
pub(crate) struct NormalizedScope {
    pages: Arc<[EntityId]>,
    entities: Option<Arc<BTreeSet<EntityId>>>,
    region: Option<(EntityId, Bounds)>,
}

impl NormalizedScope {
    pub(crate) fn new(snapshot: &Snapshot, scope: &Scope, stages: &[Stage]) -> Result<Self> {
        if matches!(scope, Scope::Entities(_))
            && stages
                .iter()
                .any(|stage| matches!(stage, Stage::Detection | Stage::Inpainting))
        {
            bail!("detection and inpainting do not support entity-only scope");
        }

        match scope {
            Scope::Project => Ok(Self {
                pages: snapshot.pages().map(|page| page.id()).collect(),
                entities: None,
                region: None,
            }),
            Scope::Pages(requested) => {
                if requested.is_empty() {
                    bail!("page scope is empty");
                }
                let requested = requested.iter().copied().collect::<BTreeSet<_>>();
                for id in &requested {
                    snapshot.page(*id)?;
                }
                let pages = snapshot
                    .pages()
                    .map(|page| page.id())
                    .filter(|id| requested.contains(id))
                    .collect::<Arc<[_]>>();
                Ok(Self {
                    pages,
                    entities: None,
                    region: None,
                })
            }
            Scope::Region { page, bounds } => {
                snapshot.page(*page)?;
                bounds.validate()?;
                Ok(Self {
                    pages: Arc::from([*page]),
                    entities: None,
                    region: Some((*page, *bounds)),
                })
            }
            Scope::Entities(requested) => {
                if requested.is_empty() {
                    bail!("entity scope is empty");
                }
                let requested = requested.iter().copied().collect::<BTreeSet<_>>();
                let mut page_set = BTreeSet::new();
                for entity in &requested {
                    snapshot.entity(*entity)?;
                    page_set.insert(containing_page(snapshot, *entity)?);
                }
                let mut hierarchy = BTreeSet::new();
                for entity in requested {
                    hierarchy.extend(snapshot.subtree(entity)?.map(|entity| entity.id()));
                }
                let entities = semantic_closure(snapshot, hierarchy);
                let pages = snapshot
                    .pages()
                    .map(|page| page.id())
                    .filter(|id| page_set.contains(id))
                    .collect::<Arc<[_]>>();
                Ok(Self {
                    pages,
                    entities: Some(Arc::new(entities)),
                    region: None,
                })
            }
        }
    }

    pub(crate) fn pages(&self) -> &[EntityId] {
        &self.pages
    }

    pub(crate) fn entities(&self) -> Option<Arc<BTreeSet<EntityId>>> {
        self.entities.clone()
    }

    pub(crate) fn region(&self, page: EntityId) -> Option<Bounds> {
        debug_assert!(self.pages.contains(&page));
        self.region
            .and_then(|(candidate, bounds)| (candidate == page).then_some(bounds))
    }
}

/// The entities an explicit selection needs to act on.
///
/// Every selected entity pulls in its own relation targets, and relations that
/// name the selected entity's semantic payload are followed back as well: a
/// text content reaches the layer that presents it, and a text region reaches
/// the content recognized from it. Only an explicitly selected entity pulls in
/// the entities that merely point at it (a bubble's flowing layers, a text
/// region's containing bubble): a bubble shared by several text blocks is in the
/// closure of each of them, so following it back from every reached entity would
/// select the block's siblings too and the run would overwrite their text.
fn semantic_closure(snapshot: &Snapshot, entities: BTreeSet<EntityId>) -> BTreeSet<EntityId> {
    let roots = entities.clone();
    let mut entities = entities;
    let mut pending = roots.iter().copied().collect::<VecDeque<_>>();
    let mut expanded = BTreeSet::new();
    while let Some(entity) = pending.pop_front() {
        if !expanded.insert(entity) {
            continue;
        }
        let mut related = Vec::new();
        for relation in snapshot.relations_from(entity, None) {
            let value = relation.value();
            if relevant(&value.kind) {
                related.push(value.target);
            }
        }
        for relation in snapshot.relations_to(entity, None) {
            let value = relation.value();
            if relevant(&value.kind) && (roots.contains(&entity) || payload(&value.kind)) {
                related.push(value.source);
            }
        }
        for related in related {
            if entities.insert(related) {
                pending.push_back(related);
            }
        }
    }
    entities
}

fn relevant(kind: &koharu_scene::RelationKind) -> bool {
    payload(kind) || placement(kind)
}

/// The relations whose target is the source's semantic payload, such as a
/// layer's content or a content's text region.
fn payload(kind: &koharu_scene::RelationKind) -> bool {
    [Presents::KIND, RecognizedFrom::KIND].contains(&kind.as_str())
}

/// The relations that place a text in a shared region. Following these back
/// from every reached entity would fan a single block out to its siblings.
fn placement(kind: &koharu_scene::RelationKind) -> bool {
    [FitsTo::KIND, FlowsIn::KIND, Inside::KIND].contains(&kind.as_str())
}

pub(crate) fn contains_entity(
    snapshot: &Snapshot,
    page: EntityId,
    entities: Option<&BTreeSet<EntityId>>,
    region: Option<Bounds>,
    entity: EntityId,
) -> Result<bool> {
    if containing_page(snapshot, entity)? != page {
        return Ok(false);
    }
    if let Some(entities) = entities {
        return Ok(entities.contains(&entity));
    }
    let Some(bounds) = region else {
        return Ok(true);
    };
    let Some(geometry) = resolved_geometry(snapshot, entity)? else {
        return Ok(false);
    };
    Ok(bounds.intersects(&geometry))
}

/// The geometry a region test measures `entity` by.
///
/// Only rasters and text the user has framed carry a `Geometry` of their own. A
/// text layer keeps its box in relations: the text region its content was
/// recognized from, which is also the anchor the renderer's balloon flow uses,
/// or, for text without a detected region, the automatic placement the layer
/// fits or flows in. Resolving the detected text region before the bubble keeps
/// a region from selecting every block of a bubble it only partly covers.
pub(crate) fn resolved_geometry(snapshot: &Snapshot, entity: EntityId) -> Result<Option<Geometry>> {
    if let Some(geometry) = snapshot.component::<Geometry>(entity)? {
        return Ok(Some(geometry));
    }
    if snapshot.component::<TextLayout>(entity)?.is_none() {
        return Ok(None);
    }
    let layer = snapshot.text_layer(entity)?;
    if let Some(presents) = snapshot.relation_from::<Presents>(entity)?
        && let Some(recognized) =
            snapshot.relation_from::<RecognizedFrom>(presents.value().target)?
        && let Some(geometry) = snapshot.component::<Geometry>(recognized.value().target)?
    {
        return Ok(Some(geometry));
    }
    match layer.automatic_target()? {
        Some(region) => Ok(Some(region.geometry()?)),
        None => Ok(None),
    }
}

pub(crate) fn point_in_polygon(point: (f32, f32), polygon: &[(f32, f32)]) -> bool {
    let mut inside = false;
    let mut previous = polygon[polygon.len() - 1];
    for &current in polygon {
        if (current.1 > point.1) != (previous.1 > point.1) {
            let intersection_x = (previous.0 - current.0) * (point.1 - current.1)
                / (previous.1 - current.1)
                + current.0;
            if point.0 < intersection_x {
                inside = !inside;
            }
        }
        previous = current;
    }
    inside
}

fn containing_page(snapshot: &Snapshot, mut entity: EntityId) -> Result<EntityId> {
    loop {
        if snapshot.page(entity).is_ok() {
            return Ok(entity);
        }
        entity = snapshot
            .parent(entity)?
            .ok_or_else(|| anyhow::anyhow!("entity is not contained by a page"))?;
    }
}

pub(crate) fn geometry_extents(geometry: &Geometry) -> Option<(f64, f64, f64, f64)> {
    let first = geometry.points.first()?;
    let mut min_x = first.x;
    let mut min_y = first.y;
    let mut max_x = first.x;
    let mut max_y = first.y;
    for point in &geometry.points[1..] {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    Some((min_x, min_y, max_x, max_y))
}

#[cfg(test)]
mod tests {
    use koharu_scene::{
        At, BubbleRegion, EntityId, FlowsIn, Geometry, PageDraft, Presents, RecognizedFrom,
        Session, Snapshot, TextLayout, TextLayoutKind, TextRegion,
    };

    use super::*;

    fn layout() -> TextLayout {
        TextLayout {
            origin: koharu_scene::Origin::User,
            kind: TextLayoutKind::Paragraph,
            angle_degrees: None,
        }
    }

    #[derive(Clone, Copy)]
    struct Block {
        content: EntityId,
        layer: EntityId,
        region: EntityId,
    }

    async fn page() -> (Session, Snapshot, EntityId) {
        let mut session = Session::memory().await.unwrap();
        let mut id = None;
        let patch = session
            .snapshot()
            .patch(|edit| {
                id = Some(edit.add_page(PageDraft::new("page", 200.0, 200.0), At::End)?);
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        (session, snapshot, id.unwrap())
    }

    #[tokio::test]
    async fn region_scope_resolves_a_layer_through_its_text_region() {
        let (mut session, snapshot, page) = page().await;
        let mut ids = None;
        let patch = snapshot
            .patch(|edit| {
                let bubble = edit.add_analysis_region::<BubbleRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(10.0, 10.0, 180.0, 180.0),
                    None,
                )?;
                let inside_region = edit.add_analysis_region::<TextRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(30.0, 30.0, 20.0, 20.0),
                    None,
                )?;
                let inside_content = edit.add_text_content(page, At::End)?;
                let inside_layer = edit.add_text_layer(page, At::End, inside_content, &layout())?;
                edit.relate::<RecognizedFrom>(inside_content, inside_region)?;
                edit.relate::<FlowsIn>(inside_layer, bubble)?;

                let outside_region = edit.add_analysis_region::<TextRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(150.0, 150.0, 20.0, 20.0),
                    None,
                )?;
                let outside_content = edit.add_text_content(page, At::End)?;
                let outside_layer =
                    edit.add_text_layer(page, At::End, outside_content, &layout())?;
                edit.relate::<RecognizedFrom>(outside_content, outside_region)?;
                edit.relate::<FlowsIn>(outside_layer, bubble)?;

                let fitted_region = edit.add_analysis_region::<TextRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(40.0, 40.0, 10.0, 10.0),
                    None,
                )?;
                let fitted_content = edit.add_text_content(page, At::End)?;
                let fitted_layer = edit.add_text_layer(page, At::End, fitted_content, &layout())?;
                edit.relate::<FitsTo>(fitted_layer, fitted_region)?;

                ids = Some((inside_layer, outside_layer, fitted_layer));
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let (inside_layer, outside_layer, fitted_layer) = ids.unwrap();
        let scope = NormalizedScope::new(
            &snapshot,
            &Scope::Region {
                page,
                bounds: Bounds {
                    x: 20.0,
                    y: 20.0,
                    width: 40.0,
                    height: 40.0,
                },
            },
            &[crate::Stage::Translation],
        )
        .unwrap();

        let contains = |entity| contains_entity(&snapshot, page, None, scope.region(page), entity);
        assert!(
            contains(inside_layer).unwrap(),
            "a detected block inside the region is selected"
        );
        assert!(
            contains(fitted_layer).unwrap(),
            "a block that fits its text region is selected"
        );
        assert!(
            !contains(outside_layer).unwrap(),
            "a block outside the region stays out even though its bubble overlaps"
        );
    }

    #[tokio::test]
    async fn entity_scope_does_not_follow_a_shared_bubble_to_siblings() {
        let (mut session, snapshot, page) = page().await;
        let mut blocks = None;
        let patch = snapshot
            .patch(|edit| {
                let bubble = edit.add_analysis_region::<BubbleRegion>(
                    page,
                    At::End,
                    &Geometry::rectangle(10.0, 10.0, 180.0, 180.0),
                    None,
                )?;
                let block = |edit: &mut koharu_scene::Edit, left: f64| {
                    let region = edit.add_analysis_region::<TextRegion>(
                        page,
                        At::End,
                        &Geometry::rectangle(left, left, 20.0, 20.0),
                        None,
                    )?;
                    let content = edit.add_text_content(page, At::End)?;
                    let layer = edit.add_text_layer(page, At::End, content, &layout())?;
                    edit.relate::<RecognizedFrom>(content, region)?;
                    edit.relate::<FlowsIn>(layer, bubble)?;
                    Ok::<_, koharu_scene::Error>(Block {
                        content,
                        layer,
                        region,
                    })
                };
                let first = block(edit, 30.0)?;
                let second = block(edit, 150.0)?;
                blocks = Some((bubble, first, second));
                Ok(())
            })
            .unwrap();
        let snapshot = session.commit(patch).await.unwrap().snapshot;
        let (bubble, first, second) = blocks.unwrap();

        let layer_scope = NormalizedScope::new(
            &snapshot,
            &Scope::Entities(vec![first.layer]),
            &[crate::Stage::Translation],
        )
        .unwrap();
        let selected = layer_scope.entities().unwrap();
        assert!(selected.contains(&first.layer));
        assert!(selected.contains(&first.content));
        assert!(!selected.contains(&second.layer));
        assert!(!selected.contains(&second.content));
        assert_eq!(
            snapshot
                .relation_from::<Presents>(first.layer)
                .unwrap()
                .unwrap()
                .value()
                .target,
            first.content
        );

        let content_scope = NormalizedScope::new(
            &snapshot,
            &Scope::Entities(vec![first.content]),
            &[crate::Stage::Translation],
        )
        .unwrap();
        let selected = content_scope.entities().unwrap();
        assert!(selected.contains(&first.layer));
        assert!(!selected.contains(&second.layer));

        // A selected text region reaches its content and the layer that presents
        // it, and still not the sibling block.
        let region_scope = NormalizedScope::new(
            &snapshot,
            &Scope::Entities(vec![first.region]),
            &[crate::Stage::Translation],
        )
        .unwrap();
        let selected = region_scope.entities().unwrap();
        assert!(selected.contains(&first.content));
        assert!(selected.contains(&first.layer));
        assert!(!selected.contains(&second.layer));
        assert!(!selected.contains(&second.content));

        // Selecting the bubble itself is explicit: every block that flows in it
        // is part of that selection.
        let bubble_scope = NormalizedScope::new(
            &snapshot,
            &Scope::Entities(vec![bubble]),
            &[crate::Stage::Translation],
        )
        .unwrap();
        let selected = bubble_scope.entities().unwrap();
        assert!(selected.contains(&first.layer));
        assert!(selected.contains(&second.layer));
    }
}
