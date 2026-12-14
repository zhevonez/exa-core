use serde_json::Value;

/// Рекурсивно добавляет отсутствующие ключи из `defaults` в `target`,
/// сохраняя существующие значения и любые дополнительные ключи администратора.
pub(crate) fn merge_missing_json(target: &mut Value, defaults: &Value) -> bool {
    let (Value::Object(target_map), Value::Object(default_map)) = (target, defaults) else {
        return false;
    };

    let mut changed = false;
    for (key, default_val) in default_map {
        match target_map.get_mut(key) {
            Some(existing_val) => {
                if merge_missing_json(existing_val, default_val) {
                    changed = true;
                }
            }
            None => {
                target_map.insert(key.clone(), default_val.clone());
                changed = true;
            }
        }
    }
    changed
}