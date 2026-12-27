//! Comments above an entry that an edit removes. The TOML editor holds everything between the
//! previous entry and a table's header, so also a heading or a block that was commented out.

use toml_edit::{DocumentMut, Item, Key, RawString, Table};

/// The comment lines above `item`, and the document position of its first header, if it has one.
pub(super) fn above(key: &Key, item: &Item) -> (String, Option<isize>) {
    let mut found = Vec::new();
    collect(key, item, &mut found);
    found.sort_by_key(|(position, _)| *position);
    let first = found.iter().find_map(|(position, _)| *position);
    (found.into_iter().map(|(_, text)| text).collect(), first)
}

fn collect(key: &Key, item: &Item, found: &mut Vec<(Option<isize>, String)>) {
    match item {
        Item::Table(table) if table.is_dotted() => {
            if let Some((key, item)) = first_entry(table) {
                collect(key, item, found);
            }
        }
        Item::Table(table) => collect_table(table, found),
        Item::ArrayOfTables(tables) => {
            for table in tables {
                collect_table(table, found);
            }
        }
        Item::Value(_) => found.push((None, lines(key.leaf_decor().prefix()))),
        Item::None => {}
    }
}

fn first_entry(table: &Table) -> Option<(&Key, &Item)> {
    let (name, _) = table.iter().next()?;
    table.get_key_value(name)
}

/// The comments above the header of `table` and of the tables below it. Those between its own
/// keys belong to it.
fn collect_table(table: &Table, found: &mut Vec<(Option<isize>, String)>) {
    if !table.is_implicit() {
        found.push((table.position(), lines(table.decor().prefix())));
    }
    for (name, item) in table {
        let dotted = item.as_table().is_some_and(Table::is_dotted);
        if !item.is_value()
            && !dotted
            && let Some((key, item)) = table.get_key_value(name)
        {
            collect(key, item, found);
        }
    }
}

/// Whole lines with a comment in them, or nothing.
fn lines(prefix: Option<&RawString>) -> String {
    let text = prefix.and_then(RawString::as_str).unwrap_or_default();
    match text.rfind('\n') {
        Some(end) if text.contains('#') => text[..=end].to_owned(),
        _ => String::new(),
    }
}

/// The path of the entry that follows the one at `keys` below the same header, and otherwise the
/// position of that header. Dotted keys are entries of the nearest table with a header.
pub(super) fn next_entry(root: &Item, keys: &[&str]) -> Result<Vec<String>, Option<isize>> {
    for (depth, key) in keys.iter().enumerate().rev() {
        let parents = &keys[..depth];
        let parent = parents
            .iter()
            .try_fold(root, |item, key| item.get(key))
            .and_then(Item::as_table)
            .ok_or(None)?;
        let next = parent
            .iter()
            .skip_while(|(name, _)| name != key)
            .skip(1)
            .find_map(|(name, item)| Some((name, first_value(item)?)));
        if let Some((name, below)) = next {
            return Ok(parents
                .iter()
                .copied()
                .chain([name])
                .chain(below)
                .map(str::to_owned)
                .collect());
        }
        if !parent.is_dotted() {
            return Err(parent.position());
        }
    }
    Err(None)
}

/// The keys below `item` to the first value that is written under the same header.
fn first_value(item: &Item) -> Option<Vec<&str>> {
    match item {
        Item::Value(_) => Some(Vec::new()),
        Item::Table(table) if table.is_dotted() => table.iter().find_map(|(name, item)| {
            let mut keys = first_value(item)?;
            keys.insert(0, name);
            Some(keys)
        }),
        _ => None,
    }
}

/// Put `comments` above the first table behind the position `after`, or at the end of the file.
pub(super) fn put_back(document: &mut DocumentMut, comments: &str, after: Option<isize>) {
    let next = next_position(document.as_table(), after);
    if let Some(table) = next.and_then(|next| table_at(document.as_table_mut(), next)) {
        let prefix = with(comments, table.decor().prefix());
        table.decor_mut().set_prefix(prefix);
    } else {
        let trailing = with(comments, Some(document.trailing()));
        document.set_trailing(trailing);
    }
}

pub(super) fn with(comments: &str, prefix: Option<&RawString>) -> String {
    let prefix = prefix.and_then(RawString::as_str).unwrap_or_default();
    format!("{comments}{prefix}")
}

fn next_position(table: &Table, after: Option<isize>) -> Option<isize> {
    table
        .iter()
        .flat_map(|(_, item)| match item {
            Item::Table(table) => vec![table],
            Item::ArrayOfTables(tables) => tables.iter().collect(),
            _ => Vec::new(),
        })
        .flat_map(|table| {
            let own = table
                .position()
                .filter(|own| !table.is_implicit() && !table.is_dotted() && Some(*own) > after);
            [own, next_position(table, after)]
        })
        .flatten()
        .min()
}

fn table_at(table: &mut Table, position: isize) -> Option<&mut Table> {
    table
        .iter_mut()
        .flat_map(|(_, item)| match item {
            Item::Table(table) => vec![table],
            Item::ArrayOfTables(tables) => tables.iter_mut().collect(),
            _ => Vec::new(),
        })
        .find_map(|table| {
            if table.position() == Some(position) && !table.is_implicit() && !table.is_dotted() {
                Some(table)
            } else {
                table_at(table, position)
            }
        })
}
