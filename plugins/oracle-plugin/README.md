# Oracle Cloud machines

Offers machines on [Oracle Cloud](https://cloud.oracle.com) to [`bcode machine`](../machines-plugin/README.md). By
default it only makes what is [always free](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm):
ARM machines (Ampere A1) with 2 processors and 12 GB of memory together, all month, and 200 GB of disk.

You need an account of your own and Oracle's
[`oci` command](https://docs.oracle.com/iaas/Content/API/SDKDocs/cliinstall.htm). Then:

```sh
bcode machine login oracle                      # signs `oci` in, through the browser
bcode machine create work --provider oracle
bcode machine open work
```

A sign-in that `oci` has already is used as it is. Bcode reads the account and region from `~/.oci/config`, and never
the key.

## Free means free

* Before a machine is made or started, everything that the account uses is counted, whoever made it and in every
  compartment: A1 processors and memory that are on, boot and block volumes, and the hours that this month's bill has.
  What runs is expected to go on until the end of the month.
* What would be more than is free is refused, with what is used. So is everything when something cannot be read:
  "it is not known" is not "free".
* After a machine is made, processors and memory are counted again. When something else started meanwhile, the new
  machine is deleted.
* Traffic is not counted. 10 TB a month out of Oracle Cloud are free.
* Not seen are processors that other services of Oracle's take, such as container instances, until the bill has them.
  The bill is some hours late. Two computers that make a machine at the same moment each count before the other.
* `bcode machine stop` keeps the disk, which counts for the 200 GB until you delete the machine.

| Size | Processors | Memory | |
| --- | --- | --- | --- |
| `default` | 2 | 12 GB | takes all that is free |
| `small` | 1 | 6 GB | two of them are free |
| `large` | 4 | 24 GB | only with `paid = true` |
| `xlarge` | 8 | 48 GB | only with `paid = true` |

With `paid = true` nothing is refused for money. Sizes then show Oracle's
[list price](https://www.oracle.com/cloud/price-list/) with the disk, unless the whole machine is still free.

## Oracle may take a free machine back

[Oracle's rule](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm): a free
machine that did nearly nothing for 7 days, with less than 20% of its processors, network and memory, may be taken
back. Bcode does nothing to look busy. With a [store](../s3-store-plugin/README.md), work that is only on the machine
is saved by itself, and `bcode machine continue NAME` goes on with it elsewhere.

"No free place" is ordinary for these machines. Every part of the region is asked once. Then Bcode goes on with the next
place, or you try again later.

## Network and access

* The first machine brings a network of its own, `bcode-machines`. Only SSH can get in, and nothing of yours is
  changed. It goes with the last machine. One that broke off is finished by the next machine, or removed.
* SSH is open to every address, as yours may change and nobody else is asked for it. Passwords are off. `ssh_from`
  allows only some networks, from the next machine on.
* The key is made for these machines alone, in `oracle-ssh` in Bcode's configuration directory. Your own keys and
  `~/.ssh/config` have no part in it. A machine can only be reached from the computer that made it.
* The host key is made before the machine, so that already the first connection is checked. It is given to the machine
  as its first instructions: who may read the details of instances in your account could read it there.
* Machines and the network carry the tag `bcode`. Nothing without it is shown, changed or deleted.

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
ssh_from = ["203.0.113.7/32"]         # who may connect; everybody otherwise
```

Machines are always made in the home region of the account, as nothing is free elsewhere.

## What it cannot do

Copies and snapshots (they need more disk than is free), a time limit (a machine runs until you stop it), what a single
machine used, and logs. Accounts of Oracle's government clouds are not supported.

## Trying it with a real account

All of this was only tested against a stand-in for the service. In this order, these show whether it holds:

```sh
oci iam region list                                      # `oci` itself works
bcode machine providers --check                          # the account, and that all of the count can be read
bcode machine place --provider oracle --why              # the sizes, all of them free
bcode machine create try --provider oracle --size small  # a few minutes; "no free place" is a good answer too
bcode machine run try -- uname -m                        # aarch64
bcode machine run try -- bcode --version
bcode machine create more --provider oracle              # refused: 1 of 2 processors are used
bcode machine stop try && bcode machine start try
bcode machine recover try
bcode machine delete try
oci network vcn list --compartment-id TENANCY_OCID       # after some minutes, no `bcode-machines`
```

Look at the cost analysis in Oracle's console on the next day: it has to say 0.
