# Fetching pages with `web.fetch`

`web.fetch` requests a page directly from this machine. In two cases something about the page also
goes to another service. The `notes` in the result, or the error, then say so.

## The reader service

When the direct request fails, is answered with status 401, 403 or 429, or yields very little text,
Bcode sends the page's address to the reader service `r.jina.ai` and returns the text it extracts.
If the service fails as well, the direct result is returned.

An address is not sent there when

* its host is local, private or link-local, by name, by IP address, or because its name resolves to
  such an IP address or cannot be resolved
* it has a user or password part
* a parameter looks like a secret, by its name (`token`, `key`, `signature`, …) or its value
* a part of its path begins like a token of a well-known service (`ghp_`, `xoxb-`, …)
* the page redirected to or through an address of one of these kinds, even when the fetch then failed

Only secrets recognised in this way are kept back. An unknown token in the path, as in a private
sharing link, is not recognised: turn the service off if you fetch such pages.

Turn the service off with:

```toml
[web_search.fetch]
reader_service = false
```

## Prompts

With a `prompt`, the page's text (up to 40,000 characters), its title and its address are sent to
Gemini or, without a Gemini key, to Perplexity, which answers the prompt. An address in which a secret
is recognised is withheld. This also applies to pages on local hosts. Nothing is sent when there
is no key for either, or when `provider` is `none` or `content`. To make that the default, set
`BCODE_WEB_FETCH_PROVIDER=none`.

## Rendered pages

With `render`, the program in `web_search.fetch.rendered.command` or `BCODE_WEB_RENDER_COMMAND` is
run with the address as its only argument and prints the page's HTML. When it exits, reaches its time
limit or is cancelled, the processes it started are ended too.

The limit is 60 seconds. `timeout_ms` does not change it, as that is for network requests. Set another
one with:

```toml
[web_search.fetch.rendered]
timeout_ms = 120000
```
