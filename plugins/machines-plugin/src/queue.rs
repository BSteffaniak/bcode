//! Starts that no command works on any more: what the background does with them, and the commands
//! that the user has for them.
use super::{
    Create, Made, Queue, SetUp, Settings, Untaken, Wares, equip, note_end, now, packed,
    printable_lines, start_task, unpack, wait, wanted_layers,
};
use crate::{
    carry::keep_work,
    placement::starts::{CANCELLED, Held, MOST_TRIES, Starts, State},
    providers::{Provider, Providers},
    record,
};
use bcode_client::BcodeClient;
use bcode_machine_models::Machine;
use futures_util::future::join_all;

/// Finish the starts whose command ended before their machine was ready, all at once.
pub(super) async fn finish_all(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
) {
    let left = Starts::here().left_behind(now()).into_iter();
    let each = left.map(async |mut held| {
        if let Err(error) = Box::pin(go_on(client, providers, settings, &mut held)).await {
            eprintln!("{}: {}", held.start.name, printable_lines(&error));
        }
    });
    join_all(each).await;
}

/// Go on with one, and note why it fails.
async fn go_on(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    held: &mut Held,
) -> Result<(), String> {
    let done = Box::pin(finish_one(client, providers, settings, held)).await;
    let Err(failure) = done else {
        return Ok(());
    };
    if held.start.state == State::Cancelled {
        return Ok(());
    }
    held.start.note = Some(failure.text.clone());
    if failure.is_certain {
        held.start.tries += 1;
        held.start.tried = now();
        // It may have been about to be given its task.
        held.turn(State::Made)?;
    } else {
        // The user is told, and nobody sends it again.
        held.finish()?;
    }
    Err(failure.text)
}

/// Set a machine up that was made for a command that ended, and give its task to an agent. All but
/// the last can be repeated.
async fn finish_one(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    held: &mut Held,
) -> Result<(), Untaken> {
    let name = held.start.name.clone();
    let wanted = held.start.wanted.clone();
    let wanted = wanted.ok_or_else(|| "nobody knows what it was made for".to_owned())?;
    let provider = providers.named(&held.start.commitment.provider).await?;
    let id = held.start.machine.clone().unwrap_or_default();
    let Some(machine) = provider.look_up(&id).await? else {
        held.start.note = Some("its machine was gone before it was ready".to_owned());
        held.finish()?;
        Starts::here().is_gone(&provider.info.provider_id, &id, now())?;
        return Ok(());
    };
    let machine = wait(provider, machine).await?;
    note_end(&Starts::here(), &provider.info.provider_id, &machine);
    let set_up = held.start.set_up.clone().unwrap_or_default();
    Box::pin(set_up_again(
        client, settings, provider, &machine, &wanted, set_up,
    ))
    .await?;
    if held.is_cancelled() {
        held.clear_up(Some(provider)).await?;
        return Err(CANCELLED.to_owned().into());
    }
    let claim = record::claim(&provider.info.provider_id, &machine.id);
    let made = Made {
        provider,
        machine,
        claim,
        is_again: false,
        held: None,
    };
    let agent = match &wanted.here {
        Some(here) => {
            let chosen = wanted.fresh.agent.clone();
            made.bring(settings, here, chosen).await?
        }
        None => crate::config::AgentConfig::default(),
    };
    let Some(task) = &wanted.task else {
        eprintln!("{name}: it is ready");
        held.start.note = Some("it is ready, though its command had ended".to_owned());
        return Ok(held.finish()?);
    };
    if let Err(error) = held.gives() {
        held.clear_up(Some(provider)).await?;
        return Err(error.into());
    }
    let file = wanted.task_file.as_deref();
    start_task(settings, provider, &made.machine, agent, task, file).await?;
    held.start.note = Some(format!(
        "its agent has the task, though its command had ended. Look at it with `bcode machine open \
         {name}`"
    ));
    Ok(held.finish()?)
}

/// Do the setup as the command would have, from its beginning.
async fn set_up_again(
    client: &BcodeClient,
    settings: &Settings,
    provider: &Provider<'_>,
    machine: &Machine,
    wanted: &Create,
    set_up: SetUp,
) -> Result<(), String> {
    let Some(record) = set_up.record else {
        return Ok(());
    };
    let profile = record.profile.clone();
    let with = wanted.fresh.with.clone();
    let (names, layers) = wanted_layers(settings, profile.as_deref(), with)?;
    // A credential that is missing shows before anything changes.
    let wares = Wares::read_new(settings, provider, record, set_up.is_elsewhere).await?;
    if set_up.unpacks
        && let Some(packs) = packed(client, settings, &layers).await
    {
        unpack(&packs, provider, machine).await;
    }
    equip(provider, machine, wares, &layers, &names).await?;
    keep_work(client, settings, provider, machine).await;
    Ok(())
}

/// The commands for starts.
pub(super) async fn run(
    client: &BcodeClient,
    providers: &Providers<'_>,
    settings: &Settings,
    command: Queue,
) -> Result<(), String> {
    match command {
        Queue::Start { name } => {
            let left = Starts::here().left(&name);
            let mut held = left.ok_or_else(|| {
                format!("nothing called {name} waits, unless a process works on it just now")
            })?;
            // Whoever is here sees what goes wrong.
            held.start.tries = MOST_TRIES;
            Box::pin(go_on(client, providers, settings, &mut held)).await?;
            println!("{}", held.start.name);
            held.start.note = None;
            held.save()
        }
        Queue::Cancel { name } => {
            let starts = Starts::here();
            starts.cancel(&name)?;
            starts.settle(providers, false).await;
            println!("{name}: cancelled");
            Ok(())
        }
        // It needs no provider first.
        Queue::Release { .. } => Ok(()),
    }
}
