# Oracle Cloud machines

Offers machines on [Oracle Cloud](https://cloud.oracle.com) to [`bcode machine`](../machines-plugin/README.md). By
default it only makes what is [always free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm):
ARM machines (Ampere A1) with 2 processors and 12 GB of memory together, all month, and 200 GB of disk.

You need an account of your own and Oracle's
[`oci` command](https://docs.oracle.com/iaas/Content/API/SDKDocs/cliinstall.htm). Then:

```sh
bcode machine login oracle                      # allows the account of `oci`, or signs in through the browser
bcode machine create work --provider oracle
bcode machine open work
```

That `oci` is signed in does not make Oracle Cloud a place for Bcode, as the account may be your employer's. It takes one
of these: `bcode machine login oracle`, naming `--provider oracle` once in a terminal, or a section
`[plugins.config."bcode.oracle"]` in your `bcode.toml`. The first two hold for that one account.

A profile of `oci` that works is used as it is. One that Oracle does not accept any more is only replaced after a question.
Bcode reads the account and region from `~/.oci/config`, and never the key.

## Free means free

* Before a machine is made or started, everything that the account uses is counted, whoever made it: A1 processors and
  memory that are on, in every compartment and every region of the account, the boot and block volumes in its home
  region, and the hours of this month. What runs is expected to go on until the end of the month.
* What would be more than is free is refused, with what is used. So is everything when something cannot be read:
  "it is not known" is not "free".
* Oracle's bill comes [up to 48 hours late](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/costanalysisoverview.htm).
  For its last days, A1 machines that are there count as if they had been on all the time, also those that
  are off. A bill without any entry, while such a machine is older than that, is taken as "not known".
* **What was deleted in these days is not seen until it is billed.** When the free hours of the month then run out, the
  hours that were not seen cost money. For one machine with 2 processors and 12 GB that ran for two whole days, that is
  about 1.82 USD by the price list (0.038 USD an hour). It is no upper limit: more machines, larger ones that you made
  yourself, or a bill that comes later than Oracle says cost more.
* After a machine is made, all is counted again, up to three times. When something else came meanwhile and each count says
  that it is too much, the new machine is deleted again. When it cannot be counted, the machine stays, and `create` and
  `list` say so with the command that deletes it. `bcode machine providers --check` counts again.
* When Oracle does not tell what is used, no new machine is made. One that is there can still be started, so that you
  get at your work: `bcode machine start` says that it might cost money and asks. Where nobody can answer, it takes
  `bcode machine start NAME --yes`. What is too much for certain is never started.
* Oracle has no limit that stops costs: a [budget](https://docs.oracle.com/en-us/iaas/Content/Billing/Concepts/budgetsoverview.htm)
  there only sends mails. An account that was never upgraded to a paid one
  [is not charged](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier.htm). Bcode does not look which one you have.
* Traffic is not counted. 10 TB a month out of Oracle Cloud are free.
* Not seen are processors that other services of Oracle's take, such as container instances, until the bill has them.
  Two computers that make a machine at the same moment each count before the other.
* `bcode machine stop` keeps the disk, which counts for the 200 GB until you delete the machine.

| Size | Processors | Memory | |
| --- | --- | --- | --- |
| `default` | 2 | 12 GB | takes all that is free |
| `small` | 1 | 6 GB | two of them are free |
| `large` | 4 | 24 GB | only with `paid = true` |
| `xlarge` | 8 | 48 GB | only with `paid = true` |

`bcode machine size` gives a machine that is off another of these sizes. Its disk and its address stay.

With `paid = true` nothing is refused for money. Sizes then show Oracle's
[list price](https://www.oracle.com/cloud/price-list/) with the disk, unless the whole machine is still free.

## Oracle may take a free machine back

[Oracle's rule](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm): a free
machine that did nearly nothing for 7 days, with less than 20% of its processors, network and memory, may be taken
back. It does not say what becomes of the disk. Bcode does nothing to look busy. With a
[store](../s3-store-plugin/README.md), work that is only on the machine is saved by itself, and
`bcode machine continue NAME` goes on with it elsewhere.

"No free place" is ordinary for these machines. Every part of the region is asked once. Then Bcode goes on with the next
place, or you try again later.

## Network and access

* The first machine brings a network of its own, `bcode-machines`. Only SSH can get in, beside the message that a packet
  was too large. It goes with the last machine. One that broke off is finished by the next machine, or removed.
* Bcode only adds and removes what it made itself. Rules and routes that you add there stay, and while a machine, a subnet
  or anything else of yours is in the network, all of it stays. Once that is out, the next `bcode machine list` removes it.
* Removing it goes on in the background. When something cannot be looked at, it stops for this time, `bcode machine
  providers --check` says why, and the next `bcode machine list` tries again. The network itself costs nothing.
* SSH is open to every address, as yours may change and nobody else is asked for it. Passwords are off. `ssh_from`
  allows only some networks. **It only holds for machines that are made afterwards**: those that are there keep what they
  were made with, whether that lets more in or less.
* The key is made for these machines alone, in `oracle-ssh` in Bcode's configuration directory. Your own keys and
  `~/.ssh/config` have no part in it. A machine can only be reached from the computer that made it.
* The host key is made before the machine, so that already the first connection is checked. It is given to the machine
  as its first instructions: who may read the details of instances in your account could read it there.
* Machines and the network carry the tag `bcode`. Nothing without it is shown, changed or deleted.

## Another account or compartment

Bcode only shows the machines of the `profile` and `compartment` that are configured now. When you change these, `bcode
machine list` says how many machines are elsewhere, and does not take them for deleted. Configure the earlier place again to
use or delete them. If you no longer have that account, remove the files in `~/.local/state/bcode/oracle-machines/made`.

A machine only counts as deleted when Oracle says that it is gone or ends. When the sign-in lacks the right to delete it,
that is an error.

## ARM

Machines run Ubuntu 24.04 on `aarch64`. Bcode installs its release for that. Your
[layers](../machines-plugin/README.md#profiles-and-layers) have to work there too: give one that does not
`architecture = "x86_64"`, and it is refused before a machine is made.

## Settings

Everything is optional, and only your own `bcode.toml` counts, never one in a repository:

```toml
[plugins.config."bcode.oracle"]
paid = false                          # `true` also makes machines that cost money
profile = "DEFAULT"                   # of `~/.oci/config`
compartment = "ocid1.compartment.oc1..…"   # where to make machines; the account's root otherwise
disk_gb = 50                          # of a new machine, at least 50
ssh_from = ["203.0.113.7/32"]         # who may connect to new machines, at most 12 networks; everybody otherwise
```

Machines are always made in the home region of the account, as nothing is free elsewhere.

## What it cannot do

Copies and snapshots (they need more disk than is free), a time limit (a machine runs until you stop it), what a single
machine used, and logs. Accounts of Oracle's government clouds are not supported.

## Trying it with a real account

All of this was only tested against a stand-in for the service. In this order, these show whether it holds:

```sh
oci iam region list                                      # `oci` itself works
bcode machine login oracle                               # no browser when it does, and no question
bcode machine providers --check                          # the account, and that all of the count can be read
bcode machine place --provider oracle --why              # the sizes, all of them free
bcode machine create try --provider oracle --size small  # a few minutes; "no free place" is a good answer too
bcode machine run try -- uname -m                        # aarch64
bcode machine run try -- bcode --version
bcode machine create more --provider oracle              # refused: 1 of 2 processors are used
bcode machine stop try && bcode machine start try
bcode machine recover try
bcode machine delete try
bcode machine list                                       # the machine is gone, and stays so
oci network vcn list --compartment-id TENANCY_OCID       # after some minutes, no `bcode-machines`
```

Look at the cost analysis in Oracle's console after two days: it has to say 0.
