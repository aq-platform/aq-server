use serde_json::Value;

/// Merge a cataloged field into an object, including optional fields that
/// have no stored value yet. The caller writes the resulting unit under the
/// revision fence it read.
pub fn merge_field(unit: &mut Value, path: &[&str], value: Value) -> bool {
    let Some((field, parents)) = path.split_last() else {
        return false;
    };
    let Some(parent) = parents.iter().try_fold(unit, |value, part| {
        value.get_mut(crate::decode_segment(part)?.as_str())
    }) else {
        return false;
    };
    let Some(object) = parent.as_object_mut() else {
        return false;
    };
    let Some(field) = crate::decode_segment(field) else {
        return false;
    };
    object.insert(field, value);
    true
}

/// Every changed leaf of an object replacement, including removed fields.
pub fn changed_fields(unit: &str, before: &Value, after: &Value) -> Vec<String> {
    let mut changed = Vec::new();
    collect(unit, Some(before), Some(after), &mut changed);
    changed
}

fn collect(key: &str, before: Option<&Value>, after: Option<&Value>, changed: &mut Vec<String>) {
    if before == after {
        return;
    }
    let old = before.and_then(Value::as_object);
    let new = after.and_then(Value::as_object);
    let fields: std::collections::BTreeSet<_> = old
        .into_iter()
        .chain(new)
        .flat_map(|map| map.keys())
        .collect();
    if fields.is_empty() {
        changed.push(key.to_owned());
    }
    for field in fields {
        collect(
            &format!("{key}.{}", crate::encode_segment(field)),
            old.and_then(|map| map.get(field)),
            new.and_then(|map| map.get(field)),
            changed,
        );
    }
}

/// Check all changed fields against the catalog's write classes.
pub fn authorize_changes(
    caller: crate::Caller,
    unit_class: crate::Class,
    global_conversation: Option<uuid::Uuid>,
    changed: &[String],
) -> Result<(), crate::Error> {
    for field in changed {
        let key = crate::Key::parse(field).ok_or_else(|| crate::Error::Unknown(field.clone()))?;
        let class = crate::field_class(field, unit_class, global_conversation);
        if class == crate::Class::ReadOnly {
            return Err(crate::Error::ReadOnly(field.clone()));
        }
        if !class.access(&key, caller).write {
            return Err(crate::Error::forbidden(field, class));
        }
    }
    Ok(())
}
