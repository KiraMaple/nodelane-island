use super::{ActivityId, BlobId, Form, HashMap, Owner, Presentation, Target};

#[derive(Default)]
pub(super) struct Presentations {
    visible: HashMap<ActivityId, Presentation>,
    before: HashMap<ActivityId, Presentation>,
    pending: bool,
}

impl Presentations {
    pub(super) fn get(&self, id: &ActivityId) -> Option<Presentation> {
        self.visible.get(id).copied()
    }

    pub(super) fn forget(&mut self, plugin: &str) {
        self.visible.retain(|id, _| id.plugin.as_ref() != plugin);
        self.before.retain(|id, _| id.plugin.as_ref() != plugin);
    }

    pub(super) fn update(&mut self, targets: &[Target]) {
        if !self.pending {
            // Preserve the last drained layout across all updates in this batch.
            std::mem::swap(&mut self.before, &mut self.visible);
            self.pending = true;
        }
        self.visible.clear();
        for target in targets {
            for segment in &target.segments {
                let Owner::Activity(id) = &segment.owner else {
                    continue;
                };
                match (target.id, segment.form) {
                    (BlobId::Expanded(_), _) => {
                        self.visible.insert(id.clone(), Presentation::Expanded);
                    }
                    (BlobId::Anchor(_), Form::Compact(..)) => {
                        self.visible
                            .entry(id.clone())
                            .or_insert(Presentation::Compact);
                    }
                    (BlobId::Anchor(_), Form::Minimal) => {
                        self.visible
                            .entry(id.clone())
                            .or_insert(Presentation::Minimal);
                    }
                    _ => {}
                }
            }
        }
    }

    pub(super) fn drain(&mut self) -> impl Iterator<Item = (ActivityId, Option<Presentation>)> {
        let visible = &self.visible;
        let before = &self.before;
        let changes = std::mem::take(&mut self.pending).then(|| {
            let shown = visible
                .iter()
                .filter(move |&(id, p)| before.get(id) != Some(p))
                .map(|(id, &p)| (id.clone(), Some(p)));
            let hidden = before
                .keys()
                .filter(move |&id| !visible.contains_key(id))
                .map(|id| (id.clone(), None));
            shown.chain(hidden)
        });
        changes.into_iter().flatten()
    }
}
