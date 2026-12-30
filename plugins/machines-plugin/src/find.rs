//! Finding machines by name among several providers, of which some may fail.
use crate::{
    carry::ended,
    providers::{Provider, Providers, seconds},
    record::{self, Known, Named},
};
use bcode_machine_models::Machine;
use futures_util::future::join_all;
use std::{collections::BTreeSet, time::Duration};

/// What the providers answered.
pub struct Answers<'b, 'a> {
    pub machines: Vec<(&'b Provider<'a>, Machine)>,
    /// The providers that were to be asked, also those that failed.
    pub providers: Vec<&'b Provider<'a>>,
    /// Why machines of a provider may be missing here. A provider may be named more than once.
    pub failed: Vec<(&'b Provider<'a>, String)>,
    /// What this computer remembers of the name that was looked up, where that is of no use.
    pub remembered: Vec<String>,
}

impl<'b, 'a> Answers<'b, 'a> {
    /// Whether none of a provider's machines are missing.
    pub fn is_whole(&self, provider: &Provider<'_>) -> bool {
        !self
            .failed
            .iter()
            .any(|(failed, _)| std::ptr::eq(*failed, provider))
    }

    /// The problems of providers that the user has set up.
    pub fn problems(&self) -> impl Iterator<Item = &str> {
        self.failures().map(|(_, problem)| problem)
    }

    fn failures(&self) -> impl Iterator<Item = (&'b Provider<'a>, &str)> {
        self.failed
            .iter()
            .filter(|(provider, _)| !provider.info.not_set_up && !is_beside(provider))
            .map(|(provider, problem)| (*provider, &**problem))
    }

    /// The problems of providers that nobody set up here: they show what another program knows. Most
    /// people have that program for something else, so its failure is told and is none of a command's.
    fn beside(&self) -> impl Iterator<Item = &str> {
        let failed = self.failed.iter();
        failed
            .filter(|(provider, _)| !provider.info.not_set_up && is_beside(provider))
            .map(|(_, problem)| &**problem)
    }

    /// Fails when machines may be missing, for after those that were found were shown.
    pub fn check_whole(&self) -> Result<(), String> {
        match self.problems().next() {
            Some(_) => Err(
                "some machines may be missing, because not every provider could be asked"
                    .to_owned(),
            ),
            None => Ok(()),
        }
    }

    fn tell(&self) {
        for problem in self.problems().chain(self.beside()) {
            eprintln!("{problem}");
        }
        self.tell_not_set_up();
    }

    /// Without any machine, say how the providers that were never set up are.
    pub fn tell_not_set_up(&self) {
        if self.machines.is_empty() {
            for (_, problem) in &self.failed {
                let mut told = self.problems().chain(self.beside());
                if !told.any(|told| told == problem) {
                    eprintln!("{problem}");
                }
            }
        }
    }

    /// Take the machine of this name out, unless there are several.
    fn take(&mut self, name: &str) -> Result<Option<(&'b Provider<'a>, Machine)>, String> {
        let found: Vec<_> = (0..self.machines.len())
            .filter(|at| self.machines[*at].1.name == name)
            .collect();
        match found[..] {
            [] => Ok(None),
            [at] => Ok(Some(self.machines.swap_remove(at))),
            _ => {
                let owners = found.iter().map(|at| self.machines[*at].0);
                Err(several(name, owners))
            }
        }
    }
}

/// Whether a provider only shows the list of another program.
fn is_beside(provider: &Provider<'_>) -> bool {
    provider.lists_itself().is_some()
}

/// What a machine is looked up for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Purpose {
    Use,
    /// This cannot be undone, so that there must be no doubt which one is meant.
    Delete,
}

/// The result of looking a name up.
pub enum Looked<'b, 'a> {
    Found(&'b Provider<'a>, Machine),
    /// No provider that answered has it.
    Missing(Answers<'b, 'a>),
}

/// The machines of every provider that answers. The others' problems are shown, unless they were
/// never set up and there are machines without them.
pub async fn all_machines<'a, 'b>(providers: &'b Providers<'a>) -> Answers<'b, 'a> {
    let answers = asked(providers).await;
    answers.tell();
    answers
}

/// The same, with the problems left to the caller.
pub async fn asked<'a, 'b>(providers: &'b Providers<'a>) -> Answers<'b, 'a> {
    ask(providers.all().await, providers.list_limit).await
}

/// The named machine.
pub async fn find<'a, 'b>(
    providers: &'b Providers<'a>,
    name: &str,
) -> Result<(&'b Provider<'a>, Machine), String> {
    match look_up(providers, name, Purpose::Use).await? {
        Looked::Found(provider, machine) => Ok((provider, machine)),
        Looked::Missing(answers) => Err(missing(name, &answers).await),
    }
}

/// Why there is no machine of this name.
pub async fn missing(name: &str, answers: &Answers<'_, '_>) -> String {
    if ended(answers)
        .await
        .iter()
        .any(|(work, _)| Named::new(name).did(work))
    {
        return format!("{name} ended; go on with its work with `bcode machine continue {name}`");
    }
    let problems: String = answers
        .problems()
        .chain(answers.beside())
        .chain(answers.remembered.iter().map(|told| &**told))
        .flat_map(|problem| ["\n", problem])
        .collect();
    let hint = crate::runs::named_like(name).map_or_else(String::new, |hint| format!("; {hint}"));
    format!("no machine is called {name}{hint}{problems}")
}

/// Look a machine up by its name, which may follow its provider, as in `boat/web`. The provider in
/// this computer's record of it is asked alone: others may be slow, count requests or fail. Without
/// a record, all are asked, unless the user named one.
pub async fn look_up<'a, 'b>(
    providers: &'b Providers<'a>,
    name: &str,
    purpose: Purpose,
) -> Result<Looked<'b, 'a>, String> {
    let named = Named::new(name);
    let looked = match providers.only() {
        Some(id) => exactly(providers, named, &id).await?,
        None => look_up_with(providers, named, purpose, &record::named(named)).await?,
    };
    if let Looked::Found(provider, machine) = &looked
        && let Some(record) = record::load(&provider.info.provider_id, machine)
        && (record.plugin.is_none() || record.name.as_deref() != Some(&*machine.name))
    {
        // Of an earlier version, or for another name. It only saves time.
        let _ = record::save(provider, machine, &record);
    }
    Ok(looked)
}

/// The machine of this identifier, whatever it is called by now. Neither another one of its name nor
/// the work that it left behind is meant.
async fn exactly<'a, 'b>(
    providers: &'b Providers<'a>,
    named: Named<'_>,
    id: &str,
) -> Result<Looked<'b, 'a>, String> {
    let name = named.name;
    let of = named.provider.ok_or("name its provider too")?;
    let provider = providers.wanted(of).await?;
    if let Some(problem) = provider.problem() {
        return Err(problem);
    }
    let machine = provider.look_up(id).await?.ok_or_else(|| {
        format!(
            "{name} is not there any more. Nothing was done, also to no other machine of that name"
        )
    })?;
    Ok(Looked::Found(provider, machine))
}

async fn look_up_with<'a, 'b>(
    providers: &'b Providers<'a>,
    named: Named<'_>,
    purpose: Purpose,
    records: &[Known],
) -> Result<Looked<'b, 'a>, String> {
    let mut remembered = Vec::new();
    if let Some((provider, machine)) =
        recorded(providers, named.name, records, &mut remembered).await?
    {
        return Ok(Looked::Found(provider, machine));
    }
    let asked = match named.provider {
        Some(id) => vec![providers.wanted(id).await?],
        None => providers.all().await,
    };
    let mut answers = Answers {
        remembered,
        ..ask(asked, providers.list_limit).await
    };
    let Some((provider, machine)) = answers.take(named.name)? else {
        for known in records {
            let Some(plugin) = &known.plugin else {
                continue;
            };
            if let Some(provider) = providers.of(plugin).await
                && !providers.signed_in(provider).await?.lacks_sign_in
                && provider.lacks_sign_in
            {
                return Box::pin(look_up_with(providers, named, purpose, records)).await;
            }
        }
        return Ok(Looked::Missing(answers));
    };
    if named.provider.is_none()
        && let Some((other, problem)) = doubt(&answers, provider, purpose, records)
    {
        let name = named.name;
        let (id, others) = (&provider.info.provider_id, &other.info.display_name);
        let example = match purpose {
            Purpose::Use => format!("{id}/{name}"),
            Purpose::Delete => format!("bcode machine delete {id}/{name}"),
        };
        return Err(format!(
            "{} has a machine called {name}, but the one you mean may be on {others}, which cannot \
             tell now:\n{problem}\nIf you mean the one on {}, name its provider too: `{example}`",
            provider.info.display_name, provider.info.display_name
        ));
    }
    for problem in answers.problems() {
        eprintln!("{problem}");
    }
    Ok(Looked::Found(provider, machine))
}

/// The provider that may have another machine of the name that was found, and why it cannot tell.
fn doubt<'b, 'a, 's>(
    answers: &'s Answers<'b, 'a>,
    found: &Provider<'_>,
    purpose: Purpose,
    records: &[Known],
) -> Option<(&'b Provider<'a>, &'s str)> {
    // Of an earlier version, which does not tell whom to ask alone. One that belongs to no provider
    // that told its identifier may be of any that did not.
    let may_be_of = |known: &Known, failed: &Provider<'_>| {
        known.is_of(failed)
            || !failed.is_described
                && !(answers.providers.iter())
                    .any(|provider| provider.is_described && known.is_of(provider))
    };
    answers.failures().find(|(failed, _)| match purpose {
        Purpose::Delete => true,
        Purpose::Use => {
            !std::ptr::eq(*failed, found)
                && (records.iter()).any(|known| known.plugin.is_none() && may_be_of(known, failed))
        }
    })
}

/// The machine that a record says the name belongs to, if it still exists.
async fn recorded<'a, 'b>(
    providers: &'b Providers<'a>,
    name: &str,
    records: &[Known],
    remembered: &mut Vec<String>,
) -> Result<Option<(&'b Provider<'a>, Machine)>, String> {
    let asked = records.iter().map(async |known| {
        // One that was disabled has no machines here.
        let mut provider = providers.of(known.plugin.as_deref()?).await?;
        // One that is no longer used only matters when no other has the machine.
        if !provider.info.not_set_up {
            match providers.signed_in(provider).await {
                Ok(now) => provider = now,
                Err(problem) => return Some(Err((provider, problem))),
            }
        }
        let answer = match provider.problem() {
            Some(problem) => Err(problem),
            None if !known.is_of(provider) => return None,
            None => provider.look_up(&known.id).await,
        };
        match answer {
            // It may have another name by now.
            Ok(machine) => machine
                .filter(|machine| machine.name == name)
                .map(|machine| Ok((provider, machine))),
            Err(problem) => Some(Err((provider, unanswered(name, known, provider, &problem)))),
        }
    });
    let mut found = Vec::new();
    for answer in join_all(asked).await.into_iter().flatten() {
        match answer {
            Ok(machine) => found.push(machine),
            // The user no longer uses it, which must not stand in the way of others' machines. One
            // that works and only cannot tell of this machine now is still in use.
            Err((provider, told)) if provider.info.not_set_up && provider.problem().is_some() => {
                remembered.push(told);
            }
            Err((_, told)) => {
                return Err(format!(
                    "{told}\nTo use a machine of another provider, name both, as in PROVIDER/{name}."
                ));
            }
        }
    }
    if found.len() > 1 {
        return Err(several(name, found.iter().map(|(provider, _)| *provider)));
    }
    Ok(found.pop())
}

/// What to tell when the provider in a record cannot be asked.
fn unanswered(name: &str, known: &Known, provider: &Provider<'_>, problem: &str) -> String {
    format!(
        "{name} is remembered as a machine of {}, which cannot tell about it now:\n{problem}\n\
         If that machine is gone, drop it with `bcode machine forget {}/{name}`.",
        provider.info.display_name, known.provider
    )
}

/// Ask these providers at once. One that takes longer than `limit` hides no other's machines.
pub async fn ask<'a, 'b>(providers: Vec<&'b Provider<'a>>, limit: Duration) -> Answers<'b, 'a> {
    let asked = providers.iter().map(async |provider| {
        if let Some(problem) = provider.problem() {
            return (Vec::new(), vec![problem]);
        }
        let list = tokio::time::timeout(limit, provider.machines()).await;
        let late = || Err(provider.says(&format!("did not answer within {}", seconds(limit))));
        match list.unwrap_or_else(|_| late()) {
            Ok(list) => {
                let problems = list.problems.iter();
                let problems = problems.map(|problem| provider.says(problem)).collect();
                (list.machines, problems)
            }
            Err(problem) => (Vec::new(), vec![problem]),
        }
    });
    let answers = join_all(asked).await;
    let mut machines = Vec::new();
    let mut failed = Vec::new();
    for (provider, (listed, problems)) in providers.iter().copied().zip(answers) {
        machines.extend(listed.into_iter().map(|machine| (provider, machine)));
        failed.extend(problems.into_iter().map(|problem| (provider, problem)));
    }
    Answers {
        machines,
        providers,
        failed,
        remembered: Vec::new(),
    }
}

fn several<'p>(name: &str, owners: impl Iterator<Item = &'p Provider<'p>>) -> String {
    let names: BTreeSet<_> = owners
        .map(|owner| format!("{}/{name}", owner.info.provider_id))
        .collect();
    let names: Vec<_> = names.into_iter().collect();
    if names.len() == 1 {
        return format!("several machines are called {}", names[0]);
    }
    format!(
        "several machines are called {name}; name one of {}",
        names.join(", ")
    )
}

#[cfg(test)]
#[path = "find_tests.rs"]
pub mod tests;
