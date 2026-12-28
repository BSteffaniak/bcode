# boat.dev machines

Offers [boat.dev](https://boat.dev) machines to [`bcode machine`](../machines-plugin/README.md). It
uses the installed `boat` command: install it, run `bcode machine login boat`, and restart the
Bcode daemon if it was started without `boat` on its `PATH`.

* Machines carry the label `machine=managed`, which `bmux machine` uses too, so both show the same
  machines. Other sandboxes of the account are neither shown nor changed.
* They are made with `--no-env`, so the account's stored secrets never reach them.
* A copy is a fork. boat reports it ready while its disk is still arriving, when a build is far
  slower than on a finished one; Bcode waits for the disk.
* Sizes are boat's: `small`, `default`, `large`, `xlarge`.
* `boat list` tells at most 200 sandboxes, and has no option for more. When there are more machines, listing
  them fails and says so, as one that is missing would be taken for one that is gone.
* A stopped machine's disk is kept for at least 14 days. `bcode machine list` shows how many are left.
* Snapshots are saved with `machine-` before their name. Only those are shown and deleted.
* `bcode machine recover` restarts a sandbox that does not answer. `logs` shows its commands of the last 24
  hours, and `usage` its hours and money.
* Actions of its own, for `bcode machine action`: `publish-port` gives a port an HTTPS address, and `desktop`
  tells the address of the desktop.
* A stopped machine can start with another size, larger or smaller, for `bcode machine size`. boat refuses a
  smaller one when what is on the disk does not fit, and larger ones than the plan has.
* `bcode machine status` shows the hours of the usual size that the plan still pays for and how long they
  last at the present rate, counting every running sandbox of the account.
* For the [choice of a place](../../docs/machine-placement.md) it tells the sizes that the plan has with their
  prices, and how many sandboxes run of those that can. It does not tell what the account is charged, as `boat`
  tells that only for one sandbox.
* A machine that Bcode asks for as an attempt has the label `attempt=NAME`. When the answer is lost, it is found
  by that. Five minutes after the time that the request had, it is certain that there is none.
