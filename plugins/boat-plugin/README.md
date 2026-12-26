# boat.dev machines

Offers [boat.dev](https://boat.dev) machines to [`bcode machine`](../machines-plugin/README.md). It
uses the installed `boat` command and its sign-in: install it, run `boat login`, and restart the
Bcode daemon if it was started without `boat` on its `PATH`.

* Machines carry the label `machine=managed`, which `bmux machine` uses too, so both show the same
  machines. Other sandboxes of the account are neither shown nor changed.
* They are made with `--no-env`, so the account's stored secrets never reach them.
* A copy is a fork. boat reports it ready while its disk is still arriving, when a build is far
  slower than on a finished one; Bcode waits for the disk.
* Sizes are boat's: `small`, `default`, `large`, `xlarge`.
* A stopped machine's disk is kept for boat's retention period, 14 days at the time of writing.
* `bcode machine status` shows the hours of the usual size that the plan still pays for and how long they
  last at the present rate, counting every running sandbox of the account.
