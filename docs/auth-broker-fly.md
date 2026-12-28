# Your auth broker on Fly.io

One small always-on machine that holds your sign-ins, so that remote machines need none. What it
does and every setting are in the [plugin's README](../plugins/auth-broker-plugin/README.md). The
gateway for GitHub Actions is deployed [separately](github-actions-fly.md).

[`bcode broker up --on fly`](../plugins/fly-broker-plugin/README.md) does all of this with one command. The
steps here are for an image of your own, or a broker that several people run.

## Set it up

Work in a private directory outside the repository.

1. Give your computer its owner identity. Keep the file private; it prints the key to configure.

   ```sh
   bcode auth-broker init --device ~/.config/bcode/auth-broker-owner.json \
     --broker-url https://YOUR_APP.fly.dev --name laptop
   ```

2. Copy `deploy/auth-broker/fly.relay.toml` to `fly.toml` and
   `deploy/auth-broker/broker.relay.toml.example` to `broker.toml`. Replace every `UNSET` value and
   remove the services you do not want.

3. Create the app, and store each key that `broker.toml` names. `import` reads `NAME=value` lines
   until Ctrl-D, which keeps the keys out of your shell's history. A GitHub App's key has several
   lines, so give it from its file:

   ```sh
   fly apps create YOUR_APP
   fly secrets import --stage
   (printf 'GITHUB_APP_KEY="""'; cat app.private-key.pem; printf '"""\n') | fly secrets import --stage
   ```

4. Deploy one machine. Never run two: they would replace each other's sign-ins.

   ```sh
   fly deploy --ha=false --config fly.toml --dockerfile BCODE/deploy/auth-broker/Dockerfile BCODE
   ```

   `BCODE` is your checkout. Its private files are not sent: `Dockerfile.dockerignore` lists what is.

5. For a ChatGPT plan, sign in on the broker and paste back the address the browser ends on:

   ```sh
   fly ssh console --pty -C "/bin/bash /opt/broker/relay.sh login chatgpt plan"
   ```

6. Check it from your computer. This prints `{}`:

   ```sh
   bcode auth-broker machines --device ~/.config/bcode/auth-broker-owner.json list
   ```

Then name the broker in `[plugins.config."bcode.machines".broker]`, and
[`bcode machine create`](../plugins/machines-plugin/README.md) connects each new machine to it.

## Run it

* Change `broker.toml` or a key with another `fly deploy` or `fly secrets import`. Both restart the
  broker. Requests in progress fail, and tools repeat them.
* `fly logs` shows why it does not start. It never shows keys, prompts or answers.
* The volume holds the machine list and renewable sign-ins. After restoring an old copy, sign in
  to ChatGPT again, since its earlier tokens were used up.
* If your computer is lost, replace its key in `broker.toml` and deploy. That also ends every token
  the broker had issued. Remove a lost machine with `bcode auth-broker machines … remove`.
