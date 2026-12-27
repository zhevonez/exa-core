use std::collections::HashMap;

use pumpkin_plugin_api::common::{NbtEntry, NbtTag, NbtTree};
use pumpkin_plugin_api::inventory::PlayerInventory;
use pumpkin_plugin_api::{Inventory, ItemStack};
use serde::{Deserialize, Serialize};

use crate::error::{ExaError, Result};

const MAX_NBT_DEPTH: usize = 512;

/// Сериализуемый аналог `common::NbtEntry`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerializableNbtEntry {
    pub key: String,
    pub value: u32,
}

/// Сериализуемый аналог `common::NbtTag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SerializableNbtTag {
    Byte(i8),
    Short(i16),
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    ByteArray(Vec<i8>),
    StringTag(String),
    ListTag(Vec<u32>),
    Compound(Vec<SerializableNbtEntry>),
    IntArray(Vec<i32>),
    LongArray(Vec<i64>),
}

/// Сериализуемый снимок `common::NbtTree`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SerializableNbtTree {
    pub root: u32,
    pub tags: Vec<SerializableNbtTag>,
}

impl From<NbtTree> for SerializableNbtTree {
    fn from(tree: NbtTree) -> Self {
        Self {
            root: tree.root,
            tags: tree.tags.into_iter().map(Into::into).collect(),
        }
    }
}

impl From<&SerializableNbtTree> for NbtTree {
    fn from(tree: &SerializableNbtTree) -> Self {
        Self {
            root: tree.root,
            tags: tree.tags.iter().map(Into::into).collect(),
        }
    }
}

impl From<NbtTag> for SerializableNbtTag {
    fn from(tag: NbtTag) -> Self {
        match tag {
            NbtTag::Byte(v) => Self::Byte(v),
            NbtTag::Short(v) => Self::Short(v),
            NbtTag::Int(v) => Self::Int(v),
            NbtTag::Long(v) => Self::Long(v),
            NbtTag::Float(v) => Self::Float(v),
            NbtTag::Double(v) => Self::Double(v),
            NbtTag::ByteArray(v) => Self::ByteArray(v),
            NbtTag::StringTag(v) => Self::StringTag(v),
            NbtTag::ListTag(v) => Self::ListTag(v),
            NbtTag::Compound(entries) => Self::Compound(
                entries
                    .into_iter()
                    .map(|e| SerializableNbtEntry {
                        key: e.key,
                        value: e.value,
                    })
                    .collect(),
            ),
            NbtTag::IntArray(v) => Self::IntArray(v),
            NbtTag::LongArray(v) => Self::LongArray(v),
        }
    }
}

impl From<&SerializableNbtTag> for NbtTag {
    fn from(tag: &SerializableNbtTag) -> Self {
        match tag {
            SerializableNbtTag::Byte(v) => Self::Byte(*v),
            SerializableNbtTag::Short(v) => Self::Short(*v),
            SerializableNbtTag::Int(v) => Self::Int(*v),
            SerializableNbtTag::Long(v) => Self::Long(*v),
            SerializableNbtTag::Float(v) => Self::Float(*v),
            SerializableNbtTag::Double(v) => Self::Double(*v),
            SerializableNbtTag::ByteArray(v) => Self::ByteArray(v.clone()),
            SerializableNbtTag::StringTag(v) => Self::StringTag(v.clone()),
            SerializableNbtTag::ListTag(v) => Self::ListTag(v.clone()),
            SerializableNbtTag::Compound(entries) => Self::Compound(
                entries
                    .iter()
                    .map(|e| NbtEntry {
                        key: e.key.clone(),
                        value: e.value,
                    })
                    .collect(),
            ),
            SerializableNbtTag::IntArray(v) => Self::IntArray(v.clone()),
            SerializableNbtTag::LongArray(v) => Self::LongArray(v.clone()),
        }
    }
}

impl SerializableNbtTree {
    /// Краткое текстовое представление ключей корневого Compound (удобно для отладки NBT хоста).
    #[must_use]
    pub fn debug_root_keys(&self) -> Vec<String> {
        match self.tags.get(self.root as usize) {
            Some(SerializableNbtTag::Compound(entries)) => {
                entries.iter().map(|e| e.key.clone()).collect()
            }
            _ => Vec::new(),
        }
    }
}

/// Нормализует ключ предмета в формат `minecraft:<lower>` (если namespace не указан).
#[must_use]
pub fn normalize_item_key(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains(':') {
        trimmed
    } else {
        format!("minecraft:{trimmed}")
    }
}

/// Убирает префикс `minecraft:` для лаконичного отображения ключа предмета.
#[must_use]
pub fn short_item_key(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed.strip_prefix("minecraft:").unwrap_or(trimmed)
}

/// Проверяет, является ли registry key шалкером (любого цвета).
#[must_use]
pub fn is_shulker_box_key(registry_key: &str) -> bool {
    let clean = registry_key
        .strip_prefix("minecraft:")
        .unwrap_or(registry_key);
    clean == "shulker_box" || clean.ends_with("_shulker_box")
}

/// Полный сериализуемый снимок `ItemStack`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ItemSnapshot {
    pub nbt: SerializableNbtTree,
}

impl ItemSnapshot {
    pub async fn from_stack(stack: &ItemStack) -> Result<Option<Self>> {
        let maybe_tree = stack.to_nbt().await.map_err(ExaError::Host)?;
        Ok(maybe_tree.map(|tree| Self {
            nbt: SerializableNbtTree::from(tree),
        }))
    }

    #[must_use]
    pub fn to_stack(&self) -> Option<ItemStack> {
        let tree = NbtTree::from(&self.nbt);
        ItemStack::from_nbt(&tree)
    }

    pub async fn snapshot_slots(slots: &[Option<ItemStack>]) -> Result<Vec<Option<Self>>> {
        let mut out = Vec::with_capacity(slots.len());
        for slot in slots {
            match slot {
                Some(stack) => out.push(Self::from_stack(stack).await?),
                None => out.push(None),
            }
        }
        Ok(out)
    }

    #[must_use]
    pub fn restore_slots(snapshots: &[Option<Self>]) -> Vec<Option<ItemStack>> {
        snapshots
            .iter()
            .map(|opt| opt.as_ref().and_then(Self::to_stack))
            .collect()
    }

    pub async fn snapshot_inventory(inventory: &Inventory) -> Result<Vec<Option<Self>>> {
        let items = inventory.get_all_items();
        Self::snapshot_slots(&items).await
    }

    pub async fn restore_inventory(inventory: &Inventory, snapshots: &[Option<Self>]) {
        let items = Self::restore_slots(snapshots);
        inventory.set_all_items(items).await;
    }

    /// Читает вложенные предметы из предмета-контейнера (шалкера, сундука и т.д.).
    /// Поддерживает `components."minecraft:container"` (1.20.5+) и legacy `BlockEntityTag.Items`.
    pub async fn read_container(
        container_stack: &ItemStack,
        max_slots: usize,
    ) -> Result<Vec<Option<ItemStack>>> {
        let Some(snap) = Self::from_stack(container_stack).await? else {
            return Ok(std::iter::repeat_with(|| None).take(max_slots).collect());
        };
        let trees = extract_container_slots(&snap.nbt, max_slots);
        Ok(trees
            .into_iter()
            .map(|opt| opt.and_then(|t| ItemStack::from_nbt(&NbtTree::from(&t))))
            .collect())
    }

    /// Записывает отредактированные слоты обратно в предмет-контейнер (сохраняя имя/цвет/прочие NBT)
    /// и возвращает обновлённый `ItemStack`.
    pub async fn write_container(
        base_stack: &ItemStack,
        slots: &[Option<ItemStack>],
    ) -> Result<Option<ItemStack>> {
        let Some(base_snap) = Self::from_stack(base_stack).await? else {
            return Ok(None);
        };
        let mut slot_trees = Vec::with_capacity(slots.len());
        for s in slots {
            match s {
                Some(item) => {
                    slot_trees.push(Self::from_stack(item).await?.map(|sn| sn.nbt));
                }
                None => slot_trees.push(None),
            }
        }
        let updated = inject_container_slots(&base_snap.nbt, &slot_trees);
        Ok(ItemStack::from_nbt(&NbtTree::from(&updated)))
    }
    /// Возвращает строковый идентификатор предмета (`id`), например `"minecraft:diamond"`.
    #[must_use]
    pub fn item_id(&self) -> Option<&str> {
        let idx = find_compound_field(&self.nbt.tags, self.nbt.root, "id")?;
        match self.nbt.tags.get(idx as usize)? {
            SerializableNbtTag::StringTag(s) if !s.is_empty() => Some(s.as_str()),
            _ => None,
        }
    }

    /// Возвращает нормализованный `minecraft:<name>` ключ предмета.
    #[must_use]
    pub fn normalized_item_id(&self) -> Option<String> {
        self.item_id().map(normalize_item_key)
    }

    /// Возвращает количество предметов в стаке (из `count` или legacy `Count`, минимум `1`).
    #[must_use]
    pub fn count(&self) -> u32 {
        let idx = find_compound_field(&self.nbt.tags, self.nbt.root, "count")
            .or_else(|| find_compound_field(&self.nbt.tags, self.nbt.root, "Count"));
        let Some(idx) = idx else {
            return 1;
        };
        match self.nbt.tags.get(idx as usize) {
            Some(SerializableNbtTag::Int(v)) if *v > 0 => *v as u32,
            Some(SerializableNbtTag::Byte(v)) if *v > 0 => *v as u32,
            Some(SerializableNbtTag::Short(v)) if *v > 0 => *v as u32,
            _ => 1,
        }
    }

    /// Возвращает копию снимка с обновлённым количеством предметов в стаке (`1..=99`).
    #[must_use]
    pub fn with_count(&self, new_count: u8) -> Self {
        let mut cloned = self.clone();
        let clamped = i32::from(new_count.max(1));
        if let Some(idx) = find_compound_field(&cloned.nbt.tags, cloned.nbt.root, "count") {
            if let Some(slot) = cloned.nbt.tags.get_mut(idx as usize) {
                *slot = SerializableNbtTag::Int(clamped);
            }
        } else if let Some(idx) = find_compound_field(&cloned.nbt.tags, cloned.nbt.root, "Count") {
            if let Some(slot) = cloned.nbt.tags.get_mut(idx as usize) {
                *slot = SerializableNbtTag::Byte(new_count.max(1) as i8);
            }
        } else {
            let val_idx = cloned.nbt.tags.len() as u32;
            cloned.nbt.tags.push(SerializableNbtTag::Int(clamped));
            set_compound_field(&mut cloned.nbt.tags, cloned.nbt.root, "count", val_idx);
        }
        cloned
    }

    /// Возвращает `true`, если у предмета есть ненулевой износ (`minecraft:damage > 0` или `tag.Damage > 0`).
    #[must_use]
    pub fn has_damage(&self) -> bool {
        if let Some(comp_idx) = find_compound_field(&self.nbt.tags, self.nbt.root, "components")
            && let Some(dmg_idx) =
                find_compound_field(&self.nbt.tags, comp_idx, "minecraft:damage")
            && read_positive_int(&self.nbt.tags, dmg_idx)
        {
            return true;
        }
        if let Some(tag_idx) = find_compound_field(&self.nbt.tags, self.nbt.root, "tag")
            && let Some(dmg_idx) = find_compound_field(&self.nbt.tags, tag_idx, "Damage")
            && read_positive_int(&self.nbt.tags, dmg_idx)
        {
            return true;
        }
        false
    }

    /// Возвращает `true`, если у предмета есть любые пользовательские компоненты (`components`) или legacy `tag`.
    #[must_use]
    pub fn has_custom_components(&self) -> bool {
        if let Some(comp_idx) = find_compound_field(&self.nbt.tags, self.nbt.root, "components")
            && let Some(SerializableNbtTag::Compound(entries)) = self.nbt.tags.get(comp_idx as usize)
            && !entries.is_empty()
        {
            return true;
        }
        if let Some(tag_idx) = find_compound_field(&self.nbt.tags, self.nbt.root, "tag")
            && let Some(SerializableNbtTag::Compound(entries)) = self.nbt.tags.get(tag_idx as usize)
            && !entries.is_empty()
        {
            return true;
        }
        find_compound_field(&self.nbt.tags, self.nbt.root, "BlockEntityTag").is_some()
    }

    /// Строгая проверка ванильности: валидный `id`, без износа, без кастомных компонентов/чар/имени
    /// и без вложенных предметов контейнера. Используется для защиты `/sell` и Buy Orders от подмены.
    #[must_use]
    pub fn is_vanilla_unmodified(&self) -> bool {
        if self.item_id().is_none() {
            return false;
        }
        if self.has_damage() || self.has_custom_components() {
            return false;
        }
        !extract_container_slots(&self.nbt, 27)
            .into_iter()
            .any(|s| s.is_some())
    }

    /// Короткое человекочитаемое имя ключа предмета (без `minecraft:`).
    #[must_use]
    pub fn short_label(&self) -> String {
        self.item_id()
            .map(short_item_key)
            .unwrap_or("unknown")
            .to_owned()
    }
}

fn read_positive_int(tags: &[SerializableNbtTag], idx: u32) -> bool {
    match tags.get(idx as usize) {
        Some(SerializableNbtTag::Int(v)) => *v > 0,
        Some(SerializableNbtTag::Short(v)) => *v > 0,
        Some(SerializableNbtTag::Byte(v)) => *v > 0,
        Some(SerializableNbtTag::Long(v)) => *v > 0,
        _ => false,
    }
}

/// Выдаёт `ItemSnapshot` в инвентарь игрока без выбрасывания на землю.
/// Если предмет не поместился целиком, возвращает остаток в виде `Some(ItemSnapshot)`
/// для безопасной отправки в `Mailbox`.
pub async fn give_snapshot_or_overflow(
    player_inv: &PlayerInventory,
    snap: &ItemSnapshot,
) -> Result<Option<ItemSnapshot>> {
    let Some(stack) = snap.to_stack() else {
        return Ok(Some(snap.clone()));
    };
    let Some(leftover) = player_inv.give_item(stack, false).await else {
        return Ok(None);
    };
    match ItemSnapshot::from_stack(&leftover).await? {
        Some(left_snap) => Ok(Some(left_snap)),
        None => Ok(Some(snap.clone())),
    }
}

/// Подсчитывает количество строго ванильных (без износа и кастомного NBT) предметов `item_id`
/// в 36 основных слотах инвентаря игрока.
pub async fn count_vanilla_items(player_inv: &PlayerInventory, item_id: &str) -> Result<u32> {
    let target = normalize_item_key(item_id);
    if target.is_empty() {
        return Ok(0);
    }
    let slots = player_inv.get_storage_contents();
    let mut total: u32 = 0;
    for slot in slots {
        let Some(stack) = slot else {
            continue;
        };
        let Some(snap) = ItemSnapshot::from_stack(&stack).await? else {
            continue;
        };
        if snap.is_vanilla_unmodified() && snap.normalized_item_id().as_deref() == Some(&target) {
            total = total.saturating_add(snap.count());
        }
    }
    Ok(total)
}

/// Изымает до `max_amount` строго ванильных предметов `item_id` из 36 основных слотов игрока
/// и возвращает **фактически изъятое** количество.
pub async fn take_vanilla_items(
    player_inv: &PlayerInventory,
    item_id: &str,
    max_amount: u32,
) -> Result<u32> {
    let target = normalize_item_key(item_id);
    if target.is_empty() || max_amount == 0 {
        return Ok(0);
    }

    let inv = player_inv.as_inventory();
    let slots = inv.get_storage_contents();
    let mut taken: u32 = 0;

    for (idx, slot) in slots.into_iter().enumerate() {
        if taken >= max_amount {
            break;
        }
        let Some(stack) = slot else {
            continue;
        };
        let Some(snap) = ItemSnapshot::from_stack(&stack).await? else {
            continue;
        };
        if !snap.is_vanilla_unmodified() || snap.normalized_item_id().as_deref() != Some(&target) {
            continue;
        }

        let have = snap.count();
        let need = max_amount - taken;
        if have <= need {
            inv.set_item(idx as u32, None).await;
            taken = taken.saturating_add(have);
        } else {
            let leftover_cnt = (have - need).min(u32::from(u8::MAX)) as u8;
            let updated = snap.with_count(leftover_cnt);
            if let Some(updated_stack) = updated.to_stack() {
                inv.set_item(idx as u32, Some(updated_stack)).await;
                taken = taken.saturating_add(need);
            }
        }
    }

    if taken > 0 {
        player_inv.sync();
    }
    Ok(taken)
}

/// Считает количество пустых слотов в основном хранилище `Inventory` (синхронно).
#[must_use]
pub fn count_empty_slots(inventory: &Inventory) -> usize {
    inventory
        .get_storage_contents()
        .into_iter()
        .filter(Option::is_none)
        .count()
}

/// Считает количество пустых слотов из 36 основных слотов `PlayerInventory` (без брони и offhand).
#[must_use]
pub fn count_empty_player_slots(inventory: &PlayerInventory) -> usize {
    inventory
        .get_storage_contents()
        .into_iter()
        .filter(Option::is_none)
        .count()
}

/// Проверяет, поместится ли пачка из `incoming_stacks` предметов в пустые слоты игрока без выбрасывания на пол.
#[must_use]
pub fn can_fit_slots(inventory: &PlayerInventory, incoming_stacks: usize) -> bool {
    count_empty_player_slots(inventory) >= incoming_stacks
}

/// Извлекает поддеревья вложенных предметов из `NbtTree` контейнера.
#[must_use]
pub fn extract_container_slots(
    tree: &SerializableNbtTree,
    max_slots: usize,
) -> Vec<Option<SerializableNbtTree>> {
    let mut out = vec![None; max_slots];
    if max_slots == 0 {
        return out;
    }

    // 1. Современный Data Components формат: root -> "components" -> "minecraft:container"
    if let Some(comp_idx) = find_compound_field(&tree.tags, tree.root, "components")
        && let Some(cont_idx) = find_compound_field(&tree.tags, comp_idx, "minecraft:container")
        && let Some(SerializableNbtTag::ListTag(entries)) = tree.tags.get(cont_idx as usize)
    {
        for &entry_idx in entries {
            let Some(slot_idx) = find_compound_field(&tree.tags, entry_idx, "slot")
                .and_then(|i| read_slot_index(&tree.tags, i))
            else {
                continue;
            };
            if slot_idx < max_slots
                && let Some(item_idx) = find_compound_field(&tree.tags, entry_idx, "item")
            {
                out[slot_idx] = extract_subtree(tree, item_idx);
            }
        }
        return out;
    }

    // 2. Legacy формат: root -> ("tag" ->) "BlockEntityTag" -> "Items"
    let bet_idx = find_compound_field(&tree.tags, tree.root, "BlockEntityTag").or_else(|| {
        find_compound_field(&tree.tags, tree.root, "tag")
            .and_then(|tag_idx| find_compound_field(&tree.tags, tag_idx, "BlockEntityTag"))
    });
    if let Some(bet) = bet_idx
        && let Some(items_idx) = find_compound_field(&tree.tags, bet, "Items")
        && let Some(SerializableNbtTag::ListTag(entries)) = tree.tags.get(items_idx as usize)
    {
        for &entry_idx in entries {
            let Some(slot_idx) = find_compound_field(&tree.tags, entry_idx, "Slot")
                .and_then(|i| read_slot_index(&tree.tags, i))
            else {
                continue;
            };
            if slot_idx < max_slots {
                out[slot_idx] = extract_subtree(tree, entry_idx);
            }
        }
    }

    out
}

/// Записывает слоты контейнера обратно в копию `base_tree`.
#[must_use]
pub fn inject_container_slots(
    base_tree: &SerializableNbtTree,
    slots: &[Option<SerializableNbtTree>],
) -> SerializableNbtTree {
    let mut tags = base_tree.tags.clone();

    let is_legacy = find_compound_field(&tags, base_tree.root, "components").is_none()
        && (find_compound_field(&tags, base_tree.root, "BlockEntityTag").is_some()
            || find_compound_field(&tags, base_tree.root, "tag")
                .and_then(|t| find_compound_field(&tags, t, "BlockEntityTag"))
                .is_some());

    if is_legacy {
        let bet_idx = find_compound_field(&tags, base_tree.root, "BlockEntityTag").or_else(|| {
            find_compound_field(&tags, base_tree.root, "tag")
                .and_then(|t| find_compound_field(&tags, t, "BlockEntityTag"))
        });

        if let Some(bet) = bet_idx {
            let mut item_indices = Vec::new();
            for (slot_idx, opt_item) in slots.iter().enumerate() {
                let Some(item_tree) = opt_item else {
                    continue;
                };
                if let Some(merged_root) = merge_subtree(&mut tags, item_tree) {
                    let slot_tag_idx = tags.len() as u32;
                    tags.push(SerializableNbtTag::Byte(slot_idx as i8));
                    set_compound_field(&mut tags, merged_root, "Slot", slot_tag_idx);
                    item_indices.push(merged_root);
                }
            }
            let list_idx = tags.len() as u32;
            tags.push(SerializableNbtTag::ListTag(item_indices));
            set_compound_field(&mut tags, bet, "Items", list_idx);
            return SerializableNbtTree {
                root: base_tree.root,
                tags,
            };
        }
    }

    // Data Components формат: root -> "components" -> "minecraft:container"
    let comp_idx = match find_compound_field(&tags, base_tree.root, "components") {
        Some(idx) => idx,
        None => {
            let idx = tags.len() as u32;
            tags.push(SerializableNbtTag::Compound(Vec::new()));
            set_compound_field(&mut tags, base_tree.root, "components", idx);
            idx
        }
    };

    let has_any = slots.iter().any(Option::is_some);
    if !has_any {
        remove_compound_field(&mut tags, comp_idx, "minecraft:container");
        return SerializableNbtTree {
            root: base_tree.root,
            tags,
        };
    }

    let mut container_entries = Vec::new();
    for (slot_idx, opt_item) in slots.iter().enumerate() {
        let Some(item_tree) = opt_item else {
            continue;
        };
        let Some(item_root) = merge_subtree(&mut tags, item_tree) else {
            continue;
        };
        let slot_val_idx = tags.len() as u32;
        tags.push(SerializableNbtTag::Int(slot_idx as i32));

        let entry_idx = tags.len() as u32;
        tags.push(SerializableNbtTag::Compound(vec![
            SerializableNbtEntry {
                key: "slot".to_owned(),
                value: slot_val_idx,
            },
            SerializableNbtEntry {
                key: "item".to_owned(),
                value: item_root,
            },
        ]));
        container_entries.push(entry_idx);
    }

    let list_idx = tags.len() as u32;
    tags.push(SerializableNbtTag::ListTag(container_entries));
    set_compound_field(&mut tags, comp_idx, "minecraft:container", list_idx);

    SerializableNbtTree {
        root: base_tree.root,
        tags,
    }
}

fn find_compound_field(tags: &[SerializableNbtTag], compound_idx: u32, key: &str) -> Option<u32> {
    match tags.get(compound_idx as usize) {
        Some(SerializableNbtTag::Compound(entries)) => {
            entries.iter().find(|e| e.key == key).map(|e| e.value)
        }
        _ => None,
    }
}

fn set_compound_field(
    tags: &mut [SerializableNbtTag],
    compound_idx: u32,
    key: &str,
    value_idx: u32,
) {
    if let Some(SerializableNbtTag::Compound(entries)) = tags.get_mut(compound_idx as usize) {
        if let Some(existing) = entries.iter_mut().find(|e| e.key == key) {
            existing.value = value_idx;
        } else {
            entries.push(SerializableNbtEntry {
                key: key.to_owned(),
                value: value_idx,
            });
        }
    }
}

fn remove_compound_field(tags: &mut [SerializableNbtTag], compound_idx: u32, key: &str) {
    if let Some(SerializableNbtTag::Compound(entries)) = tags.get_mut(compound_idx as usize) {
        entries.retain(|e| e.key != key);
    }
}

fn read_slot_index(tags: &[SerializableNbtTag], idx: u32) -> Option<usize> {
    match tags.get(idx as usize)? {
        SerializableNbtTag::Byte(b) => Some((*b as u8) as usize),
        SerializableNbtTag::Short(s) if *s >= 0 => Some(*s as usize),
        SerializableNbtTag::Int(i) if *i >= 0 => Some(*i as usize),
        _ => None,
    }
}

fn extract_subtree(tree: &SerializableNbtTree, sub_root: u32) -> Option<SerializableNbtTree> {
    let mut out_tags = Vec::new();
    let mut remap = HashMap::new();
    let new_root = copy_node(&tree.tags, sub_root, &mut remap, &mut out_tags, 0)?;
    Some(SerializableNbtTree {
        root: new_root,
        tags: out_tags,
    })
}

fn merge_subtree(
    dst_tags: &mut Vec<SerializableNbtTag>,
    sub: &SerializableNbtTree,
) -> Option<u32> {
    let mut remap = HashMap::new();
    copy_node(&sub.tags, sub.root, &mut remap, dst_tags, 0)
}

fn copy_node(
    src: &[SerializableNbtTag],
    idx: u32,
    remap: &mut HashMap<u32, u32>,
    dst: &mut Vec<SerializableNbtTag>,
    depth: usize,
) -> Option<u32> {
    if depth > MAX_NBT_DEPTH {
        return None;
    }
    if let Some(&mapped) = remap.get(&idx) {
        return Some(mapped);
    }
    let tag = src.get(idx as usize)?.clone();

    let new_idx = dst.len() as u32;
    dst.push(SerializableNbtTag::Byte(0));
    remap.insert(idx, new_idx);

    let converted = match tag {
        SerializableNbtTag::ListTag(children) => {
            let mut new_children = Vec::with_capacity(children.len());
            for child in children {
                new_children.push(copy_node(src, child, remap, dst, depth + 1)?);
            }
            SerializableNbtTag::ListTag(new_children)
        }
        SerializableNbtTag::Compound(entries) => {
            let mut new_entries = Vec::with_capacity(entries.len());
            for e in entries {
                let v = copy_node(src, e.value, remap, dst, depth + 1)?;
                new_entries.push(SerializableNbtEntry {
                    key: e.key,
                    value: v,
                });
            }
            SerializableNbtTag::Compound(new_entries)
        }
        scalar => scalar,
    };

    dst[new_idx as usize] = converted;
    Some(new_idx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_shulker_keys() {
        assert!(is_shulker_box_key("minecraft:shulker_box"));
        assert!(is_shulker_box_key("minecraft:red_shulker_box"));
        assert!(is_shulker_box_key("light_blue_shulker_box"));
        assert!(!is_shulker_box_key("minecraft:chest"));
    }

    #[test]
    fn serializable_nbt_roundtrip() {
        let tree = NbtTree {
            root: 0,
            tags: vec![
                NbtTag::Compound(vec![NbtEntry {
                    key: "id".to_owned(),
                    value: 1,
                }]),
                NbtTag::StringTag("minecraft:diamond".to_owned()),
            ],
        };

        let ser = SerializableNbtTree::from(tree);
        let json = serde_json::to_string(&ser).unwrap_or_default();
        let decoded: SerializableNbtTree = serde_json::from_str(&json).unwrap_or(SerializableNbtTree {
            root: 99,
            tags: Vec::new(),
        });
        assert_eq!(ser, decoded);

        let back = NbtTree::from(&decoded);
        assert_eq!(back.root, 0);
        assert_eq!(back.tags.len(), 2);
    }

    #[test]
    fn container_inject_and_extract_components_roundtrip() {
        let base_shulker = SerializableNbtTree {
            root: 0,
            tags: vec![
                SerializableNbtTag::Compound(vec![SerializableNbtEntry {
                    key: "id".to_owned(),
                    value: 1,
                }]),
                SerializableNbtTag::StringTag("minecraft:shulker_box".to_owned()),
            ],
        };

        let diamond = SerializableNbtTree {
            root: 0,
            tags: vec![
                SerializableNbtTag::Compound(vec![
                    SerializableNbtEntry {
                        key: "id".to_owned(),
                        value: 1,
                    },
                    SerializableNbtEntry {
                        key: "count".to_owned(),
                        value: 2,
                    },
                ]),
                SerializableNbtTag::StringTag("minecraft:diamond".to_owned()),
                SerializableNbtTag::Int(32),
            ],
        };

        let mut slots = vec![None; 27];
        slots[5] = Some(diamond.clone());

        let with_items = inject_container_slots(&base_shulker, &slots);
        let extracted = extract_container_slots(&with_items, 27);
        assert_eq!(extracted.len(), 27);
        assert!(extracted[0].is_none());
        assert_eq!(extracted[5], Some(diamond));
    }

    #[test]
    fn extracts_legacy_block_entity_items() {
        let legacy = SerializableNbtTree {
            root: 0,
            tags: vec![
                SerializableNbtTag::Compound(vec![SerializableNbtEntry {
                    key: "BlockEntityTag".to_owned(),
                    value: 1,
                }]),
                SerializableNbtTag::Compound(vec![SerializableNbtEntry {
                    key: "Items".to_owned(),
                    value: 2,
                }]),
                SerializableNbtTag::ListTag(vec![3]),
                SerializableNbtTag::Compound(vec![
                    SerializableNbtEntry {
                        key: "Slot".to_owned(),
                        value: 4,
                    },
                    SerializableNbtEntry {
                        key: "id".to_owned(),
                        value: 5,
                    },
                ]),
                SerializableNbtTag::Byte(12),
                SerializableNbtTag::StringTag("minecraft:emerald".to_owned()),
            ],
        };

        let slots = extract_container_slots(&legacy, 27);
        assert!(slots[12].is_some());
        if let Some(ref item) = slots[12] {
            assert!(item.debug_root_keys().contains(&"id".to_owned()));
        }
    }

    #[test]
    fn vanilla_validation_rejects_damaged_and_custom_components() {
        let plain = ItemSnapshot {
            nbt: SerializableNbtTree {
                root: 0,
                tags: vec![
                    SerializableNbtTag::Compound(vec![
                        SerializableNbtEntry {
                            key: "id".to_owned(),
                            value: 1,
                        },
                        SerializableNbtEntry {
                            key: "count".to_owned(),
                            value: 2,
                        },
                    ]),
                    SerializableNbtTag::StringTag("minecraft:diamond".to_owned()),
                    SerializableNbtTag::Int(16),
                ],
            },
        };

        assert_eq!(plain.item_id(), Some("minecraft:diamond"));
        assert_eq!(plain.count(), 16);
        assert!(plain.is_vanilla_unmodified());
        assert_eq!(plain.with_count(5).count(), 5);
        assert_eq!(normalize_item_key("DIAMOND"), "minecraft:diamond");
        assert_eq!(short_item_key("minecraft:diamond"), "diamond");

        let damaged = ItemSnapshot {
            nbt: SerializableNbtTree {
                root: 0,
                tags: vec![
                    SerializableNbtTag::Compound(vec![
                        SerializableNbtEntry {
                            key: "id".to_owned(),
                            value: 1,
                        },
                        SerializableNbtEntry {
                            key: "components".to_owned(),
                            value: 2,
                        },
                    ]),
                    SerializableNbtTag::StringTag("minecraft:diamond_pickaxe".to_owned()),
                    SerializableNbtTag::Compound(vec![SerializableNbtEntry {
                        key: "minecraft:damage".to_owned(),
                        value: 3,
                    }]),
                    SerializableNbtTag::Int(42),
                ],
            },
        };
        assert!(damaged.has_damage());
        assert!(damaged.has_custom_components());
        assert!(!damaged.is_vanilla_unmodified());
    }
}