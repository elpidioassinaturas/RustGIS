//! Attribute joins kept on a layer (#4161). A join adds the fields of a table or layer to the
//! layer's rows by a key, as columns named `<joined>.<field>` after the layer's own. The engine
//! works them out again when either side changes. They are never part of the layer's own data:
//! saving the project or writing to the layer's source leaves them out ([`Layer::own_dataset`]).

use std::borrow::Cow;
use std::sync::Weak;

use rustgis_data::{Dataset, Field};
use serde::{Deserialize, Serialize};

use crate::Layer;

/// The most joins of one layer that are worked out.
pub const MAX_JOINS: usize = 16;

/// A table or layer joined to a layer by a key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Join {
    /// What the joined fields' names begin with: the joined table's or layer's name when the join
    /// was added.
    pub name: String,
    /// The standalone table or layer of the same map that is joined, by its name now.
    pub from: String,
    /// The layer's key field.
    pub field: String,
    /// The joined side's key field.
    pub from_field: String,
    /// What the engine has worked out; not saved.
    #[serde(skip)]
    pub applied: Applied,
}

/// What a join's columns were last worked out from.
#[derive(Clone, Debug, Default)]
pub struct Applied {
    /// The names of the columns the join added to the layer's data.
    pub fields: Vec<String>,
    /// The layer's rows once every join was worked out: an edit gives them another identity.
    pub rows: Weak<rustgis_data::Table>,
    /// The joined side's rows and fields as read.
    pub from_rows: Weak<rustgis_data::Table>,
    pub from_fields: Vec<Field>,
    /// The joined table's or layer's runtime identity (and whether it is a table), which follows
    /// it through a rename. 0: not found yet.
    pub from_instance: u64,
    pub from_is_table: bool,
    /// Why the join's fields aren't there, as last said: said again only when it changes.
    pub failed: Option<String>,
    /// The repeated keys of the joined side, as last counted.
    pub duplicates: usize,
}

/// Takes the columns named in `names` out of `dataset`; the other columns stay shared.
fn remove_columns(dataset: &mut Dataset, names: &[&str]) {
    for i in (0..dataset.fields.len()).rev() {
        if dataset.fields.get(i).is_some_and(|f| names.contains(&f.name.as_str())) {
            dataset.fields.remove(i);
            dataset.features.remove_column(i);
        }
    }
}

impl Layer {
    fn joined_names(&self) -> Vec<&str> {
        self.joins.iter().flat_map(|j| j.applied.fields.iter().map(String::as_str)).collect()
    }

    /// The name of the join that added the field named exactly `field`.
    pub fn joined_by(&self, field: &str) -> Option<&str> {
        self.joins.iter().find(|j| j.applied.fields.iter().any(|f| f == field)).map(|j| j.name.as_str())
    }

    /// The layer's data without its joined columns: what is saved and written to its source.
    /// Shares every other column with the layer's data.
    pub fn own_dataset(&self) -> Cow<'_, Dataset> {
        let names = self.joined_names();
        if names.is_empty() {
            return Cow::Borrowed(&self.dataset);
        }
        let mut own = self.dataset.clone();
        remove_columns(&mut own, &names);
        Cow::Owned(own)
    }

    /// Takes the joined columns off the layer's data; the joins stay, to be worked out again.
    pub fn detach_joins(&mut self) {
        let fields: Vec<String> = self.joins.iter_mut().flat_map(|j| std::mem::take(&mut j.applied.fields)).collect();
        if !fields.is_empty() {
            remove_columns(&mut self.dataset, &fields.iter().map(String::as_str).collect::<Vec<_>>());
        }
    }
}
