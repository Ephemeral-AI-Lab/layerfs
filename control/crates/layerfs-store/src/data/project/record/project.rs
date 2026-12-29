//! A project's record, `store/<store>/project/<project>/record.json` (#536
//! §9.2): its name, its LayerStack (a PostgreSQL Store's) and when it was
//! made. The record also holds the sqlite project's manifest, which
//! `sandbox/files.rs` reads and writes with the rest kept.
use crate::admin::record::store::{StoreRecord, StoreRef};
use crate::admin::route::executor::{self, Executor};
use layerfs_history::LayerStackId;
use layerfs_home::disk::{now_ms, paths, read_record, with_field, write_entity};
use layerfs_home::record::intent::Op;
use layerfs_home::reply::outcome::refused;
use layerfs_protocol::provision::manifest::StoreManifest;
use layerfs_protocol::sdk::unhex;
use layerfs_protocol::sdk::{SdkRefusal, SdkValue};
use std::path::Path;

type Result<T> = std::result::Result<T, SdkRefusal>;

/// A missing field and an undecodable field have distinct diagnostics.
/// Neither tells the reader whether the Store still holds a project.
pub(super) fn manifest_field(value: &SdkValue, field: &str) -> Result<Option<StoreManifest>> {
    let Some(SdkValue::Bytes(bytes)) = value.get(field) else {
        return Ok(None);
    };
    StoreManifest::decode(bytes).map(Some).map_err(|error| {
        refused(
            "Failed",
            format!("the project record's `{field}` does not decode: {error}"),
        )
    })
}

/// One project's record as read (fields kept whole and in order).
#[derive(Clone, Debug)]
pub struct ProjectRecord {
    store: String,
    name: String,
    fields: SdkValue,
}

impl ProjectRecord {
    /// Project `name` of Store `store`'s record `value`, as read; a missing
    /// record is `SdkValue::Null` (a summary then shows no `created`).
    pub fn from_record(store: &str, name: &str, value: SdkValue) -> Self {
        Self {
            store: store.to_owned(),
            name: name.to_owned(),
            fields: value,
        }
    }

    /// The record of project `name` of Store `store` in `home`, if any.
    pub fn read(home: &Path, store: &str, name: &str) -> Result<Option<Self>> {
        Ok(read_record(&paths::project_record(home, store, name))?
            .map(|value| Self::from_record(store, name, value)))
    }

    /// The record a Store's listing finds: its name and LayerStack.
    pub fn found(store: &str, name: &str, stack: SdkValue) -> Self {
        let fields = SdkValue::map([("name", SdkValue::text(name)), ("stack", stack)]);
        Self::from_record(store, name, fields)
    }

    /// The record a PostgreSQL Init writes: its name, LayerStack and now.
    pub fn initialised(store: &str, name: &str, stack: SdkValue) -> Self {
        Self::found(store, name, stack).created_now()
    }

    /// The record with `created` set to now.
    pub fn created_now(self) -> Self {
        let fields = with_field(self.fields, "created", SdkValue::Int(now_ms()));
        Self { fields, ..self }
    }

    /// Writes the record under `home`.
    pub fn write(&self, home: &Path) -> Result<()> {
        write_entity(
            &paths::project_record(home, &self.store, &self.name),
            &self.fields,
        )
    }

    /// This record with each of `other`'s fields set over its own.
    pub fn with_fields_of(self, other: &Self) -> Self {
        let mut fields = self.fields;
        if let SdkValue::Map(given) = &other.fields {
            for (name, value) in given {
                fields = with_field(fields, name, value.clone());
            }
        }
        Self { fields, ..self }
    }

    /// When the project was made, as its record holds it.
    pub fn created(&self) -> Option<&SdkValue> {
        self.fields.get("created")
    }

    /// Whether this record is one that must carry a Store manifest: a
    /// sqlite Store this computer runs locally. A PostgreSQL record holds
    /// its `stack` instead, and a worker-placed sqlite record is written and
    /// read on its machine, so both stay valid here (c7).
    fn local_sqlite(&self, home: &Path, store: &StoreRecord) -> bool {
        let Ok(kind) = store.store_ref() else {
            return false;
        };
        matches!(kind, StoreRef::Sqlite { .. })
            && matches!(executor::plan(home, kind), Ok(Executor::Local))
    }

    fn require_manifest(&self, field: &str) -> Result<()> {
        if manifest_field(&self.fields, field)?.is_none() {
            return Err(refused(
                "Failed",
                format!("the project record's `{field}` is missing"),
            ));
        }
        Ok(())
    }

    /// Whether this record can be used at all (c7): a local sqlite project
    /// has a `manifest` that decodes, and an `installed` it carries decodes
    /// too. A PostgreSQL record and a worker-placed sqlite record are always
    /// complete here (see [`Self::local_sqlite`]).
    pub fn complete(&self, home: &Path, store: &StoreRecord) -> Result<()> {
        if !self.local_sqlite(home, store) {
            return Ok(());
        }
        self.require_manifest("manifest")?;
        manifest_field(&self.fields, "installed")?;
        Ok(())
    }

    /// A local sqlite record is ready only with both manifests. This is
    /// the decision `project.get`/`project.list` and the project doctor share.
    pub fn ready(&self, home: &Path, store: &StoreRecord) -> Result<()> {
        if !self.local_sqlite(home, store) {
            return Ok(());
        }
        self.require_manifest("manifest")?;
        self.require_manifest("installed")
    }

    /// The project's LayerStack identity as its record holds it (S §4.2):
    /// the `manifest`'s stack for a local SQLite record, the record's
    /// `stack` for a PostgreSQL or worker record. A record with neither has
    /// none; its Store's filtered listing is then matched by name.
    pub fn stack(&self) -> Option<Vec<u8>> {
        if let Some(SdkValue::Bytes(bytes)) = self.fields.get("manifest") {
            if let Ok(manifest) = StoreManifest::decode(bytes) {
                return Some(manifest.stack.to_vec());
            }
        }
        self.fields.get_text("stack").and_then(unhex)
    }

    /// The project's LayerStack as its record holds it ([`stack`](Self::stack)),
    /// if that is one.
    pub fn stack_id(&self) -> Option<LayerStackId> {
        LayerStackId::from_slice(&self.stack()?).ok()
    }

    /// A modern Init can recover only its own reserved Stack. Old records
    /// had an explicit uncertainty flag and could lack a Stack entirely.
    pub(super) fn recoverable_install(&self, op: &Op) -> bool {
        if !matches!(op.phase(), "install" | "record") {
            return false;
        }
        match self.stack_id() {
            Some(stack) => self.identifies(stack),
            None => {
                ["stack", "manifest", "installed"]
                    .iter()
                    .all(|key| self.field(key).is_none())
                    && matches!(
                        self.field(layerfs_home::record::intent::FIELD)
                            .and_then(|op| op.get("uncertain")),
                        Some(SdkValue::Bool(_))
                    )
            }
        }
    }

    /// Worker cleanup needs positive evidence. Every identity present must
    /// agree, even if the discovery reader could use a different field.
    pub(crate) fn identifies(&self, stack: LayerStackId) -> bool {
        if let Some(value) = self.field("name") {
            if !matches!(value, SdkValue::Text(name) if name == self.name()) {
                return false;
            }
        }
        for field in ["manifest", "installed"] {
            if self.field(field).is_some()
                && !matches!(
                    manifest_field(&self.fields, field),
                    Ok(Some(m)) if m.stack == stack.to_bytes()
                )
            {
                return false;
            }
        }
        match self.field("stack") {
            Some(SdkValue::Text(id)) => unhex(id).as_deref() == Some(stack.as_slice()),
            Some(_) => false,
            None => self.field("manifest").is_some(),
        }
    }

    /// This record's project name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Reads one raw field from the record by name.
    pub fn field(&self, name: &str) -> Option<&SdkValue> {
        self.fields.get(name)
    }

    /// The record as written.
    pub fn to_record(&self) -> &SdkValue {
        &self.fields
    }

    /// The operation this record holds while an Init or a delete of the
    /// project runs (`op`), if any.
    pub fn op(&self) -> Option<Op> {
        let raw = self.fields.get(layerfs_home::record::intent::FIELD)?;
        if raw.get_text("name") == Some(super::intent::INIT) && raw.get("uncertain").is_none() {
            // Keep the Op view for diagnostics. A released owner is
            // explicit, and a killed owner is detected by owner_alive().
            let released = matches!(raw.get("owner"), Some(SdkValue::Null));
            let fields = with_field(raw.clone(), "uncertain", SdkValue::Bool(released));
            return Op::decode(&fields);
        }
        Op::decode(raw)
    }

    /// This record with `field` set to `value`.
    pub fn with(self, field: &str, value: SdkValue) -> Self {
        let fields = with_field(self.fields, field, value);
        Self { fields, ..self }
    }

    /// This record without `field`.
    pub fn without(self, field: &str) -> Self {
        let fields = match self.fields {
            SdkValue::Map(fields) => SdkValue::Map(
                fields
                    .into_iter()
                    .filter(|(name, _)| name != field)
                    .collect(),
            ),
            other => other,
        };
        Self { fields, ..self }
    }

    /// What every project answer says of the project, from its Store's
    /// record `store` (call surface 2.0): `project` (`<store>/<name>`),
    /// `store`, `engine` (none for a kind LayerFS does not read), `machine`
    /// (a sqlite Store's, the machine whose calls run in this process when
    /// its record names none; none for a
    /// PostgreSQL Store, which is on no machine) and `created_at`.
    pub fn answer(&self, store: &StoreRecord) -> Vec<(&'static str, SdkValue)> {
        let engine = store.kind().ok().map(|kind| kind.as_str().to_owned());
        let machine = crate::admin::status::state::placed(store).map(str::to_owned);
        let created = self
            .fields
            .get_int("created")
            .map(layerfs_home::reply::time::iso);
        vec![
            (
                "project",
                SdkValue::text(format!("{}/{}", self.store, self.name)),
            ),
            ("store", SdkValue::text(&self.store)),
            ("engine", SdkValue::opt_text(engine)),
            ("machine", SdkValue::opt_text(machine)),
            ("created_at", SdkValue::opt_text(created)),
        ]
    }
}
