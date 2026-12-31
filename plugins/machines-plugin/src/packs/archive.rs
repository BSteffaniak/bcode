//! Independent layer archives. Never issue a PUT link for a previously published build:
//! even another upload of the same recipe gets a fresh namespace.
use super::*;

const INVALID: &str = "invalid machine layer archive";

fn names(parts: &Parts) -> Result<Vec<String>, String> {
    if !(1..=MOST_PARTS).contains(&parts.count)
        || parts.id.len() != 32
        || !parts.id.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(INVALID.into());
    }
    Ok(parts.names("v2/blobs"))
}

fn checksum(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

// Each worker writes a separate receipt. Require exactly one in part order, even if
// one of the remote tools exited successfully without producing its expected output.
fn receipts(pack: &mut Pack, output: &str) -> Result<(), String> {
    let mut records = answer(output)?.trim().lines();
    for number in 1..=pack.parts.count {
        let mut fields = records.next().ok_or(INVALID)?.split_whitespace();
        if fields.next().and_then(|n| n.parse().ok()) != Some(number) {
            return Err(INVALID.into());
        }
        let size: u64 = fields.next().and_then(|n| n.parse().ok()).ok_or(INVALID)?;
        let hash = fields.next().ok_or(INVALID)?;
        if size == 0 || !checksum(hash) || fields.next().is_some() {
            return Err(INVALID.into());
        }
        let bytes = if number <= pack.first() {
            &mut pack.bytes
        } else {
            &mut pack.later.as_mut().ok_or(INVALID)?.bytes
        };
        *bytes = bytes.checked_add(size).ok_or(INVALID)?;
        pack.checksums.push(hash.to_owned());
    }
    if records.next().is_some() {
        return Err(INVALID.into());
    }
    Ok(())
}

fn plan(layer: &Layer, id: &str) -> Result<String, String> {
    // Use the same inventory and splitting rules as v1, but isolate concurrent plans.
    let script = plan_script(std::slice::from_ref(layer))?;
    let (before, after) = script
        .split_once("\nwork=\"$HOME/.cache/bcode-pack\"\n")
        .ok_or(INVALID)?;
    Ok(format!(
        "{before}\numask 077\nwork=\"$HOME/.bcode-pack-{id}\"\n{after}"
    ))
}

fn send(id: &str) -> String {
    format!(
        "set -euo pipefail\nwork=\"$HOME/.bcode-pack-{id}\"\n{}\necho '{MARK}'\ncat receipts/*",
        include_str!("archive/upload.sh")
    )
}

/// Upload the files and completion note of just this layer. Only signed links cross
/// the connection, on stdin; neither commands nor curl diagnostics contain them.
pub(super) async fn upload(
    store: &Store<'_>,
    provider: &Provider<'_>,
    machine: &Machine,
    layer: &Layer,
    system: &str,
) -> Result<Pack, String> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let output = remote(provider, machine, &login(&bash(&plan(layer, &id)?)), &[]).await?;
    let mut inventory = answer(&output)?.trim_matches('\n').lines();
    if system.is_empty() || inventory.next() != Some(system) {
        return Err("machine system changed while packing the layer".into());
    }
    let mut pack = planned(inventory, id, &provider.info.provider_id).ok_or(INVALID)?;
    let links = store.links(names(&pack.parts)?, true, LINKS_LAST).await?;
    let command = login(&bash(&send(&pack.parts.id)));
    let output = remote(provider, machine, &command, lines(&links).as_bytes()).await?;
    receipts(&mut pack, &output)?;
    validate(&pack)?;
    Ok(pack)
}

fn validate(pack: &Pack) -> Result<(), String> {
    let mut paths = pack
        .paths
        .iter()
        .chain(pack.later.iter().flat_map(|l| &l.paths));
    if pack.checksums.len() != pack.parts.count
        || !pack.checksums.iter().all(|hash| checksum(hash))
        || pack
            .later
            .as_ref()
            .is_some_and(|l| l.count == 0 || l.count >= pack.parts.count || l.paths.is_empty())
        || pack.paths.is_empty()
        || !paths.all(|path| {
            path.starts_with('/')
                && !path.contains(['\0', '\n', '\r'])
                && path[1..].contains('/')
                && path[1..].split('/').all(|p| !matches!(p, "" | "." | ".."))
        })
    {
        return Err(INVALID.into());
    }
    Ok(())
}

// One stream for the whole composition, with separate ordered batches of files
// and directories per layer. Keep links and arbitrary path text out of shell code.
fn batch(input: &mut String, paths: &[String], hashes: &[String], links: &[String]) {
    let _ = writeln!(input, "{} {}", paths.len(), hashes.len());
    input.push_str(&lines(paths));
    for (hash, link) in hashes.iter().zip(links) {
        let _ = writeln!(input, "{hash} {link}");
    }
}

fn append(input: &mut String, pack: &Pack, links: &[String]) {
    let (early, late) = pack.checksums.split_at(pack.first());
    let (now, then) = links.split_at(pack.first());
    batch(input, &pack.paths, early, now);
    batch(
        input,
        pack.later.as_ref().map_or(&[], |l| l.paths.as_slice()),
        late,
        then,
    );
}

fn receive() -> String {
    format!(
        "set -euo pipefail\narriving=\"{ARRIVING}\"\n{}",
        include_str!("archive/restore.sh")
    )
}

/// Restore in dependency order. One background process owns the arrival lock for
/// all deferred batches, so a subsequent layer cannot observe a gap between them.
pub(super) async fn restore(
    store: &Store<'_>,
    provider: &Provider<'_>,
    machine: &Machine,
    packs: &[Pack],
) -> Result<(), String> {
    if packs.is_empty() {
        return Ok(());
    }
    let mut input = format!("{}\n", packs.len());
    for pack in packs {
        validate(pack)?;
        let links = store.links(names(&pack.parts)?, false, LINKS_LAST).await?;
        append(&mut input, pack, &links);
    }
    remote(
        provider,
        machine,
        &login(&bash(&receive())),
        input.as_bytes(),
    )
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests;
