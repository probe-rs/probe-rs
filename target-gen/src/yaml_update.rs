//! Applies a change to a target description YAML file without rewriting the parts that did
//! not change, so that comments and formatting there survive.

use std::str::FromStr;

use anyhow::{Context, Result, bail};
use probe_rs_target::ChipFamily;
use yaml_edit::{Mapping, MappingEntry, Scalar, Sequence, YamlFile, YamlNode};
use yaml_serde::Value;

use crate::commands::elf::{compact, serialize_to_yaml_string, serialize_uncompacted};

/// Edits `original`, the YAML text of `base`, so that it describes `updated`.
///
/// Fails if the edited text does not describe `updated`.
pub fn apply_change(original: &str, base: &ChipFamily, updated: &ChipFamily) -> Result<String> {
    let base_yaml = serialize_uncompacted(base)?;
    let updated_yaml = serialize_uncompacted(updated)?;
    let edited = YamlEdit::new(original, &base_yaml, &updated_yaml)?
        .file
        .to_string();
    check_describes(&edited, updated)?;
    Ok(edited)
}

/// Edits `original`, the YAML text of `family`, towards the output of
/// [`serialize_to_yaml_string`]: it drops default values and sorts the memory regions.
///
/// Values that parse the same, like `0x08000000` and `0x8000000`, keep their spelling, but a
/// decimal number becomes hexadecimal where the serializer writes it so.
/// Block sequences lose their indentation under the key, as in the serializer output.
/// Flow collections become block collections, unless they are empty or a comment
/// would be lost.
/// Empty lines are removed.
/// Fails if the edited text does not describe `family` with sorted regions and merged flash
/// algorithms.
pub fn reformat(original: &str, family: &ChipFamily) -> Result<String> {
    let reformatted = serialize_to_yaml_string(family)?;
    let edit = YamlEdit::new(original, original, &reformatted)?;
    restyle_mapping(&edit.node, &edit.new_node, &edit.file.to_string());
    // `yaml-edit` indents the sequences that it writes, so this comes after the edits.
    let edited = clean_up_lines(&edit.file.to_string())?;
    check_describes(&edited, &compact(family))?;
    Ok(edited)
}

/// Moves each block sequence under a mapping key to the column of the key, with the comments
/// before its first item:
///
/// ```yaml
/// cores:
///   - main
/// ```
///
/// becomes
///
/// ```yaml
/// cores:
/// - main
/// ```
///
/// Removes the empty lines that are not part of a multi-line scalar.
fn clean_up_lines(yaml: &str) -> Result<String> {
    let (_file, node) = parse_mapping(yaml)?;

    let lines: Vec<&str> = yaml.split_inclusive('\n').collect();
    let line_starts = line_starts(&lines);
    let mut dedents = vec![0; lines.len()];
    unindent_mapping(&node, &line_starts, &mut dedents);
    let mut in_scalar = vec![false; lines.len()];
    mark_scalar_lines(&YamlNode::Mapping(node), &line_starts, &mut in_scalar);

    let mut cleaned = String::with_capacity(yaml.len());
    for (number, (line, dedent)) in lines.into_iter().zip(dedents).enumerate() {
        let indent = line.len() - line.trim_start_matches(' ').len();
        let content = line[indent..].trim();
        if content.is_empty() && !in_scalar[number] {
            continue;
        }
        let line = if indent >= dedent {
            &line[dedent..]
        } else if content.is_empty() || content.starts_with('#') {
            // A comment left of its sequence moves as far as it can.
            &line[indent..]
        } else {
            bail!("Line {} is indented less than its sequence", number + 1);
        };
        cleaned.push_str(line);
    }
    Ok(cleaned)
}

/// Adds the columns that the lines of the sequences in `node` move left to `dedents`, which
/// holds one count for each line. `line_starts` holds the byte offset of each line.
fn unindent_mapping(node: &Mapping, line_starts: &[usize], dedents: &mut [usize]) {
    for entry in node.entries() {
        let (Some(key), Some(value)) = (entry.key_node(), entry.value_node()) else {
            continue;
        };
        if let YamlNode::Sequence(sequence) = &value
            && !sequence.is_flow_style()
        {
            let (key_line, key_column) = position(line_starts, key.byte_range().start);
            let range = sequence.byte_range();
            let (_, first_column) = position(line_starts, range.start);
            let (last_line, _) = position(line_starts, range.end.saturating_sub(1));
            // The lines after the key, so that the comments before the first item move too.
            for dedent in &mut dedents[key_line + 1..=last_line] {
                *dedent += first_column.saturating_sub(key_column);
            }
        }
        unindent_node(&value, line_starts, dedents);
    }
}

fn unindent_node(node: &YamlNode, line_starts: &[usize], dedents: &mut [usize]) {
    match node {
        YamlNode::Mapping(node) => unindent_mapping(node, line_starts, dedents),
        YamlNode::Sequence(node) => {
            for item in node.values() {
                unindent_node(&item, line_starts, dedents);
            }
        }
        YamlNode::TaggedNode(node) => {
            if let Some(node) = node.as_mapping() {
                unindent_mapping(&node, line_starts, dedents);
            }
        }
        YamlNode::Scalar(_) | YamlNode::Alias(_) => {}
    }
}

/// Writes the values of `node` in the style that they have in `formatted`, which holds the same
/// values. `text` is the file before the first change.
fn restyle_mapping(node: &Mapping, formatted: &Mapping, text: &str) {
    // A flow collection cannot hold the block collections of `formatted`.
    if node.is_flow_style() {
        return;
    }

    // `Mapping::get` is too slow to call for each key.
    let mut formatted_entries: Vec<_> = formatted.entries().collect();
    let entries: Vec<_> = node.entries().collect();
    // Walk from the end, so that the changes do not move the values still to be changed.
    for entry in entries.into_iter().rev() {
        let key = key_text(&entry);
        let Some(position) = formatted_entries
            .iter()
            .position(|formatted| key_text(formatted) == key)
        else {
            continue;
        };
        let formatted_entry = formatted_entries.remove(position);
        let (Some(key), Some(value), Some(formatted_value)) = (
            entry.key_node(),
            entry.value_node(),
            formatted_entry.value_node(),
        ) else {
            continue;
        };
        if !has_other_style(&value, &formatted_value) {
            restyle_node(&value, &formatted_value, text);
        } else if keeps_comments(text, key.byte_range().start as usize, &value) {
            entry.set_value(&formatted_value, false);
        }
    }
}

fn key_text(entry: &MappingEntry) -> Option<String> {
    let YamlNode::Scalar(key) = entry.key_node()? else {
        return None;
    };
    Some(key.as_string())
}

fn restyle_node(node: &YamlNode, formatted: &YamlNode, text: &str) {
    match (node, formatted) {
        (YamlNode::Mapping(node), YamlNode::Mapping(formatted)) => {
            restyle_mapping(node, formatted, text);
        }
        (YamlNode::Sequence(node), YamlNode::Sequence(formatted)) if !node.is_flow_style() => {
            let items: Vec<_> = node.values().zip(formatted.values()).collect();
            for (index, (item, formatted_item)) in items.into_iter().enumerate().rev() {
                if !has_other_style(&item, &formatted_item) {
                    restyle_node(&item, &formatted_item, text);
                } else if keeps_comments(text, dash_line(text, &item), &item) {
                    node.set(index, &formatted_item);
                }
            }
        }
        (YamlNode::TaggedNode(node), YamlNode::TaggedNode(formatted)) => {
            if let (Some(node), Some(formatted)) = (node.as_mapping(), formatted.as_mapping()) {
                restyle_mapping(&node, &formatted, text);
            }
        }
        _ => {}
    }
}

/// Whether `node` is written in another style than `formatted`, which holds the same value.
fn has_other_style(node: &YamlNode, formatted: &YamlNode) -> bool {
    let is_flow_mapping = |node: &Mapping| node.is_flow_style() && !node.is_empty();
    match (node, formatted) {
        (YamlNode::Mapping(node), _) => is_flow_mapping(node),
        (YamlNode::Sequence(node), _) => node.is_flow_style() && !node.is_empty(),
        (YamlNode::TaggedNode(node), _) => {
            node.as_mapping().is_some_and(|node| is_flow_mapping(&node))
        }
        (YamlNode::Scalar(node), YamlNode::Scalar(formatted)) => {
            let is_decimal = node.value().bytes().all(|byte| byte.is_ascii_digit());
            is_decimal && formatted.value().starts_with("0x")
        }
        _ => false,
    }
}

/// Whether the comments in `text` survive when `value` is replaced. `start` is the offset of its
/// key, or of the line of its dash.
fn keeps_comments(text: &str, start: usize, value: &YamlNode) -> bool {
    let end = value.byte_range().end as usize;
    // `yaml-edit` keeps a comment after a value that is on the line of its key or dash.
    if !text[start..end].trim_end().contains('\n') {
        return true;
    }
    let line_end = text[end..].find('\n').map_or(text.len(), |len| end + len);
    !text[start..line_end].contains('#')
}

/// The offset of the line that holds the dash of the block sequence item `item`.
fn dash_line(text: &str, item: &YamlNode) -> usize {
    let mut line_start = item.byte_range().start as usize;
    loop {
        line_start = text[..line_start]
            .rfind('\n')
            .map_or(0, |newline| newline + 1);
        if line_start == 0 || text[line_start..].trim_start().starts_with('-') {
            return line_start;
        }
        line_start -= 1;
    }
}

/// Marks the lines that the scalars in `node` continue on after their first line.
fn mark_scalar_lines(node: &YamlNode, line_starts: &[usize], in_scalar: &mut [bool]) {
    match node {
        YamlNode::Mapping(node) => {
            for value in node.entries().filter_map(|entry| entry.value_node()) {
                mark_scalar_lines(&value, line_starts, in_scalar);
            }
        }
        YamlNode::Sequence(node) => {
            for item in node.values() {
                mark_scalar_lines(&item, line_starts, in_scalar);
            }
        }
        YamlNode::TaggedNode(node) => {
            if let Some(node) = node.as_mapping() {
                mark_scalar_lines(&YamlNode::Mapping(node), line_starts, in_scalar);
            }
        }
        // `byte_range` is slow, so it is only called where it is needed.
        YamlNode::Scalar(node) if node.value().contains('\n') => {
            let start = node.byte_range().start;
            let (first_line, _) = position(line_starts, start);
            let (last_line, _) = position(line_starts, start + content_len(node) as u32 - 1);
            in_scalar[first_line + 1..=last_line].fill(true);
        }
        YamlNode::Scalar(_) | YamlNode::Alias(_) => {}
    }
}

/// The length of the text of `scalar`, without the empty lines after it that are not part of its
/// value.
fn content_len(scalar: &Scalar) -> usize {
    let text = scalar.value();
    let keeps_trailing_lines =
        scalar.is_block() && text.lines().next().is_some_and(|line| line.contains('+'));
    if keeps_trailing_lines {
        text.len()
    } else {
        text.trim_end().len()
    }
}

/// Parses `yaml` and returns its top level mapping, which edits the returned file.
fn parse_mapping(yaml: &str) -> Result<(YamlFile, Mapping)> {
    // `YamlFile` keeps the comments before the document start, `Document` rejects them.
    let file = YamlFile::from_str(yaml).context("Failed to parse the target description")?;
    let Some(node) = file.document().and_then(|doc| doc.as_mapping()) else {
        bail!("A target description must be a mapping");
    };
    Ok((file, node))
}

/// The byte offset of each line.
fn line_starts(lines: &[&str]) -> Vec<usize> {
    lines
        .iter()
        .scan(0, |start, line| {
            let line_start = *start;
            *start += line.len();
            Some(line_start)
        })
        .collect()
}

/// The line and the byte column of `offset`, both counted from 0.
fn position(line_starts: &[usize], offset: u32) -> (usize, usize) {
    let offset = offset as usize;
    let line = line_starts.partition_point(|&start| start <= offset) - 1;
    (line, offset - line_starts[line])
}

fn check_describes(edited: &str, family: &ChipFamily) -> Result<()> {
    let edited_family: ChipFamily =
        yaml_serde::from_str(edited).context("The edited file does not load")?;
    if yaml_serde::to_value(edited_family)? != yaml_serde::to_value(family)? {
        bail!("The edited file does not describe the target");
    }
    Ok(())
}

/// A parsed target description, edited to hold the values of an updated one.
struct YamlEdit {
    file: YamlFile,
    /// The top level mapping of `file`.
    node: Mapping,
    /// The top level mapping of the updated description.
    new_node: Mapping,
}

impl YamlEdit {
    /// Applies the difference between `base` and `updated` to `original`.
    fn new(original: &str, base: &str, updated: &str) -> Result<Self> {
        let base: Value = yaml_serde::from_str(base).context("Failed to parse the base")?;
        let new: Value = yaml_serde::from_str(updated).context("Failed to parse the update")?;

        let (file, node) = parse_mapping(original)?;
        let (_, new_node) = parse_mapping(updated)?;
        let (Value::Mapping(base), Value::Mapping(new)) = (&base, &new) else {
            bail!("A target description must be a mapping");
        };

        update_mapping(&node, &new_node, base, new);

        Ok(Self {
            file,
            node,
            new_node,
        })
    }
}

/// Edits `node` in place. Returns `false` if the caller must replace it with `new_node`.
fn update_node(node: &YamlNode, new_node: &YamlNode, base: &Value, new: &Value) -> bool {
    match (node, new_node, base, new) {
        (
            YamlNode::TaggedNode(node),
            YamlNode::TaggedNode(new_node),
            Value::Tagged(base),
            Value::Tagged(new),
        ) if base.tag == new.tag => {
            let (Some(node), Some(new_node), Value::Mapping(base), Value::Mapping(new)) = (
                node.as_mapping(),
                new_node.as_mapping(),
                &base.value,
                &new.value,
            ) else {
                return false;
            };
            update_mapping(&node, &new_node, base, new);
        }
        (
            YamlNode::Mapping(node),
            YamlNode::Mapping(new_node),
            Value::Mapping(base),
            Value::Mapping(new),
        ) => update_mapping(node, new_node, base, new),
        (
            YamlNode::Sequence(node),
            YamlNode::Sequence(new_node),
            Value::Sequence(base),
            Value::Sequence(new),
        ) => update_sequence(node, new_node, base, new),
        _ => return false,
    }
    true
}

fn update_mapping(
    node: &Mapping,
    new_node: &Mapping,
    base: &yaml_serde::Mapping,
    new: &yaml_serde::Mapping,
) {
    let mut previous_key = None;
    for (key, new_field) in new {
        let Some(key) = key.as_str() else {
            continue;
        };
        if base.get(key) != Some(new_field) {
            let new_field_node = new_node.get(key).unwrap();
            update_field(
                node,
                previous_key,
                key,
                &new_field_node,
                base.get(key),
                new_field,
            );
        }
        if node.contains_key(key) {
            previous_key = Some(key);
        }
    }

    for key in base.keys().filter_map(Value::as_str) {
        if !new.contains_key(key) {
            node.remove(key);
        }
    }
}

/// Sets `key` in `node`. A new key goes after `previous_key`, to keep the field order.
fn update_field(
    node: &Mapping,
    previous_key: Option<&str>,
    key: &str,
    new_node: &YamlNode,
    base: Option<&Value>,
    new: &Value,
) {
    let Some(field_node) = node.get(key) else {
        match previous_key {
            Some(previous_key) => {
                node.insert_after(previous_key, key, new_node);
            }
            None => node.insert_at_index(0, key, new_node),
        }
        return;
    };
    if !base.is_some_and(|base| update_node(&field_node, new_node, base, new)) {
        node.set(key, new_node);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Edit {
    /// The base item stays, and takes the value of `new[_]`.
    Update(usize),
    /// `new[_]` is inserted. It is the base item at `from`, if that one moved here.
    Insert(usize, Option<usize>),
    Remove,
}

fn update_sequence(node: &Sequence, new_node: &Sequence, base: &[Value], new: &[Value]) {
    let items: Vec<YamlNode> = (0..base.len()).map(|i| node.get(i).unwrap()).collect();

    // Walk from the end, so that the edits do not move the items still to be edited.
    let mut index = base.len();
    for edit in align(base, new).into_iter().rev() {
        let (base_index, new_index) = match edit {
            Edit::Remove => {
                index -= 1;
                node.remove(index);
                continue;
            }
            Edit::Insert(new_index, None) => {
                node.insert(index, new_node.get(new_index).unwrap());
                continue;
            }
            Edit::Insert(new_index, Some(from)) => {
                node.insert(index, &items[from]);
                (from, new_index)
            }
            Edit::Update(new_index) => {
                index -= 1;
                (index, new_index)
            }
        };
        if base[base_index] == new[new_index] {
            continue;
        }
        let new_item = new_node.get(new_index).unwrap();
        let item = node.get(index).unwrap();
        if !update_node(&item, &new_item, &base[base_index], &new[new_index]) {
            node.set(index, &new_item);
        }
    }
}

/// The `name` of a sequence item, which identifies it when its other fields change.
fn item_name(item: &Value) -> Option<&Value> {
    let item = match item {
        Value::Tagged(tagged) => &tagged.value,
        item => item,
    };
    item.get("name")
}

fn same_item(base: &Value, new: &Value) -> bool {
    match (item_name(base), item_name(new)) {
        (Some(base_name), Some(new_name)) => base_name == new_name,
        _ => base == new,
    }
}

/// Aligns `base` with `new` on the longest common subsequence of the same items. Between two
/// aligned items, the removed and inserted items without a name pair up in order as updates. A
/// removed item that is inserted elsewhere becomes a move. Both keep the layout of the item.
fn align(base: &[Value], new: &[Value]) -> Vec<Edit> {
    let lcs = lcs_lengths(base, new);

    let mut edits = vec![];
    let (mut i, mut j) = (0, 0);
    let (mut removed, mut inserted) = (vec![], vec![]);
    while i < base.len() || j < new.len() {
        match (base.get(i), new.get(j)) {
            (Some(base_item), Some(new_item)) if same_item(base_item, new_item) => {
                close_gap(&mut edits, base, new, &mut removed, &mut inserted);
                edits.push(Edit::Update(j));
                (i, j) = (i + 1, j + 1);
            }
            (Some(_), Some(_)) if lcs[i + 1][j] >= lcs[i][j + 1] => {
                removed.push(i);
                i += 1;
            }
            (Some(_), None) => {
                removed.push(i);
                i += 1;
            }
            _ => {
                inserted.push(j);
                j += 1;
            }
        }
    }
    close_gap(&mut edits, base, new, &mut removed, &mut inserted);
    find_moves(&mut edits, base, new);
    edits
}

/// `lcs[i][j]` is the length of the longest common subsequence of `base[i..]` and `new[j..]`.
fn lcs_lengths(base: &[Value], new: &[Value]) -> Vec<Vec<usize>> {
    let mut lcs = vec![vec![0; new.len() + 1]; base.len() + 1];
    for i in (0..base.len()).rev() {
        for j in (0..new.len()).rev() {
            lcs[i][j] = if same_item(&base[i], &new[j]) {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    lcs
}

fn close_gap(
    edits: &mut Vec<Edit>,
    base: &[Value],
    new: &[Value],
    removed: &mut Vec<usize>,
    inserted: &mut Vec<usize>,
) {
    // Items with different names are different items.
    let updated = removed
        .iter()
        .zip(inserted.iter())
        .take_while(|&(&i, &j)| {
            let (base_name, new_name) = (item_name(&base[i]), item_name(&new[j]));
            base_name.is_none() || new_name.is_none() || base_name == new_name
        })
        .count();
    edits.extend(inserted.drain(..updated).map(Edit::Update));
    edits.extend(removed.drain(updated..).map(|_| Edit::Remove));
    edits.extend(inserted.drain(..).map(|j| Edit::Insert(j, None)));
    removed.clear();
}

/// Turns an insert of an item that is removed elsewhere into a move.
fn find_moves(edits: &mut [Edit], base: &[Value], new: &[Value]) {
    let mut removed = removed_items(edits);
    let is_move =
        |i: usize, j: usize| item_name(&base[i]).is_some() && same_item(&base[i], &new[j]);
    for edit in edits.iter_mut() {
        let Edit::Insert(j, from @ None) = edit else {
            continue;
        };
        if let Some(position) = removed.iter().position(|&i| is_move(i, *j)) {
            *from = Some(removed.swap_remove(position));
        }
    }
}

/// The indices of the base items that `edits` remove.
fn removed_items(edits: &[Edit]) -> Vec<usize> {
    edits
        .iter()
        .filter(|edit| !matches!(edit, Edit::Insert(..)))
        .enumerate()
        .filter_map(|(i, edit)| (*edit == Edit::Remove).then_some(i))
        .collect()
}

#[cfg(test)]
mod test {
    use std::path::Path;

    use probe_rs_target::{MemoryRegion, RamRegion};

    use super::*;

    const ORIGINAL: &str = "\
# Before the document
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  # The flash
  - !Nvm
    range:
      start: 0x08000000 # Leading zeros stay
      end: 0x08010000
    cores: [main]
  - !Ram
    name: SRAM
    range:
      start: 0x20000000
      end: 0x20004000
    cores:
    - main
    access:
      execute: false
";

    fn ram(name: &str, range: std::ops::Range<u64>) -> MemoryRegion {
        MemoryRegion::Ram(RamRegion {
            name: Some(name.to_owned()),
            range,
            cores: vec!["main".to_owned()],
            memory_ports: vec![],
            is_alias: false,
            access: None,
        })
    }

    #[test]
    fn apply_change_keeps_the_unchanged_text() {
        let base: ChipFamily = yaml_serde::from_str(ORIGINAL).unwrap();
        let mut updated = base.clone();
        let memory_map = &mut updated.variants[0].memory_map;
        let MemoryRegion::Nvm(flash) = &mut memory_map[0] else {
            unreachable!()
        };
        flash.name = Some("Flash".to_owned());
        flash.cores.push("other".to_owned());
        memory_map[1] = ram("SRAM", 0x2000_0000..0x2000_8000);
        memory_map.push(ram("SRAM2", 0x3000_0000..0x3000_1000));

        let edited = apply_change(ORIGINAL, &base, &updated).unwrap();
        assert_eq!(
            edited,
            "\
# Before the document
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  # The flash
  - !Nvm
    name: Flash
    range:
      start: 0x08000000 # Leading zeros stay
      end: 0x08010000
    cores: [main, other]
  - !Ram
    name: SRAM
    range:
      start: 0x20000000
      end: 0x20008000
    cores:
    - main
  - !Ram
    name: SRAM2
    range:
      start: 0x30000000
      end: 0x30001000
    cores:
    - main
"
        );
    }

    #[test]
    fn reformat_keeps_comments() {
        let original = "\
# Before the document
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  - !Ram
    name: SRAM # After the flash
    range:
      start: 0x20000000
      end: 0x20004000
    cores: [main]
    is_alias: false
    access:
      read: true
      boot: false
  # The flash
  - !Nvm
    range:
      start: 0x08000000 # Leading zeros stay
      end: 0x08010000
    cores:
    - main
";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        let reformatted = reformat(original, &family).unwrap();
        assert_eq!(
            reformatted,
            "\
# Before the document
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  # The flash
  - !Nvm
    range:
      start: 0x08000000 # Leading zeros stay
      end: 0x08010000
    cores:
    - main
  - !Ram
    name: SRAM # After the flash
    range:
      start: 0x20000000
      end: 0x20004000
    cores:
    - main
"
        );
    }

    #[test]
    fn reformat_unindents_sequences() {
        let original = "\
name: Test Family
variants:
  # The chip
  - name: Test Chip
    cores:
      - name: main
        type: armv8m
        core_access_options: !Arm
          ap: !v1 0

    memory_map:
# The flash
      - !Nvm
        range:
          start: 0x08000000 # Leading zeros stay
          end: 0x08010000
        cores:
          - main
        access:
          boot: true
";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        let reformatted = reformat(original, &family).unwrap();
        assert_eq!(
            reformatted,
            "\
name: Test Family
variants:
# The chip
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
# The flash
  - !Nvm
    range:
      start: 0x08000000 # Leading zeros stay
      end: 0x08010000
    cores:
    - main
    access:
      boot: true
"
        );
    }

    #[test]
    fn reformat_drops_default_stack_overflow_check() {
        let original = "\
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  - !Nvm
    range:
      start: 0x08000000
      end: 0x08010000
    cores:
    - main
  flash_algorithms:
  - algo
flash_algorithms:
- name: algo
  description: Test algorithm
  pc_program_page: 0x1
  flash_properties:
    address_range:
      start: 0x08000000
      end: 0x08010000
    page_size: 0x400
    erased_byte_value: 0xff
    program_page_timeout: 100
    erase_sector_timeout: 1000
  stack_overflow_check: true # The default
";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        let reformatted = reformat(original, &family).unwrap();
        assert_eq!(
            reformatted,
            original.replace("  stack_overflow_check: true # The default\n", "")
        );
    }

    #[test]
    fn reformat_restyles_values() {
        let original = "\
# Before the document

name: Test Family
variants:
- name: Test Chip
  cores:
  - {name: main, type: armv8m, core_access_options: !Arm {ap: !v1 0}} # The core

  memory_map:
  - !Nvm {range: {start: 0x08000000, end: 134283264}, cores: [main]}
  flash_algorithms: [algo] # The algorithm
  rtt_scan_ranges: []
flash_algorithms:
- name: algo
  description: |
    First paragraph

    Second paragraph


  # The entry point
  pc_program_page: 1
  flash_properties:
    address_range: {start: 0x08000000, end: 0x08010000}
    page_size: 256
    erased_byte_value: 255
    program_page_timeout: 100
    erase_sector_timeout: 1000
    sectors: [{size: 4096, address: 0}]
  cores: [
    main, # Kept with its comment
  ]

";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        let reformatted = reformat(original, &family).unwrap();
        assert_eq!(
            reformatted,
            "\
# Before the document
name: Test Family
variants:
- name: Test Chip
  cores:
  - # The core
    name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  - !Nvm
    range:
      start: 0x8000000
      end: 0x8010000
    cores:
    - main
  flash_algorithms: # The algorithm
  - algo
  rtt_scan_ranges: []
flash_algorithms:
- name: algo
  description: |
    First paragraph

    Second paragraph
  # The entry point
  pc_program_page: 0x1
  flash_properties:
    address_range:
      start: 0x8000000
      end: 0x8010000
    page_size: 0x100
    erased_byte_value: 0xff
    program_page_timeout: 100
    erase_sector_timeout: 1000
    sectors:
    - size: 0x1000
      address: 0x0
  cores: [
    main, # Kept with its comment
  ]
"
        );
    }

    #[test]
    fn reformat_keeps_flow_collections_with_comments() {
        let original = "\
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  - !Nvm {
      range: {start: 0x08000000, end: 0x08010000}, # The range
      cores: [main]
    }
  - !Nvm
    # The second bank
    {range: {start: 0x08010000, end: 0x08020000}, cores: [main]}
  - !Ram
    range:
      start:
        # The start
        536870912
      end: 0x20004000
    cores:
      # Before the value
      [main]
  - !Ram
    range:
      start: # Not 805306369
        # The start
        805306368
      end: 0x30001000
    cores: [
      main
    ] # After the value
  flash_algorithms:
  - algo
flash_algorithms:
- name: algo
  description: Test algorithm
  pc_program_page: 0x1
  flash_properties:
    address_range:
      start: 0x08000000
      end: 0x08010000
    page_size: 0x400
    erased_byte_value: 0xff
    program_page_timeout: 100
    erase_sector_timeout: 1000
    sectors:
    - {size: 0x1000,
       address: 0x0} # The small sectors
    - # The large sectors
      # at the end
      {size: 0x2000, address: 0x8000}
";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        assert_eq!(reformat(original, &family).unwrap(), original);
    }

    #[test]
    fn reformat_restyles_quoted_keys() {
        let original = "\
name: Test Family
variants:
- name: Test Chip
  cores:
  - name: main
    type: armv8m
    core_access_options: !Arm
      ap: !v1 0
  memory_map:
  - !Nvm
    range:
      start: 0x08000000
      end: 0x08010000
    \"cores\": [main]
";
        let family: ChipFamily = yaml_serde::from_str(original).unwrap();

        let reformatted = reformat(original, &family).unwrap();
        assert_eq!(reformatted, original.replace(" [main]", "\n    - main"));
    }

    #[test]
    fn reformat_keeps_comments_in_builtin_targets() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let comment_lines = |yaml: &str| yaml.lines().filter(|line| line.contains('#')).count();
        let mut failures = vec![];
        for dir in ["probe-rs/targets", "probe-rs-espressif/targets"] {
            for entry in std::fs::read_dir(workspace.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                let original = std::fs::read_to_string(&path).unwrap();
                let family: ChipFamily = yaml_serde::from_str(&original).unwrap();

                let reformatted = match reformat(&original, &family) {
                    Ok(reformatted) => reformatted,
                    Err(error) => {
                        failures.push(format!("{}: {error:#}", path.display()));
                        continue;
                    }
                };
                if comment_lines(&reformatted) != comment_lines(&original) {
                    failures.push(format!("{}: comments lost", path.display()));
                }
                if reformat(&reformatted, &family).ok() != Some(reformatted) {
                    failures.push(format!("{}: second reformat changes it", path.display()));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn apply_change_keeps_comments_in_builtin_targets() {
        let workspace = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let comment_lines = |yaml: &str| yaml.lines().filter(|line| line.contains('#')).count();
        let mut failures = vec![];
        for dir in ["probe-rs/targets", "probe-rs-espressif/targets"] {
            for entry in std::fs::read_dir(workspace.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                let original = std::fs::read_to_string(&path).unwrap();
                let base: ChipFamily = yaml_serde::from_str(&original).unwrap();

                let mut updated = base.clone();
                if let Some(algorithm) = updated.flash_algorithms.first_mut() {
                    algorithm.pc_init = Some(algorithm.pc_init.unwrap_or(0) + 2);
                    algorithm.stack_size = Some(0x1234);
                }
                if let Some(MemoryRegion::Ram(region)) = updated.variants[0].memory_map.first_mut()
                {
                    region.range.end += 0x10;
                }

                match apply_change(&original, &base, &updated) {
                    Ok(edited) if comment_lines(&edited) != comment_lines(&original) => {
                        failures.push(format!("{}: comments lost", path.display()))
                    }
                    Ok(_) => {}
                    Err(error) => failures.push(format!("{}: {error:#}", path.display())),
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
