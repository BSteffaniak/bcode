# S3 store

Keeps files for [`bcode machine`](../machines-plugin/README.md#prepared-machines) in a bucket of
yours, at any service that speaks S3: Cloudflare R2, Amazon S3, Backblaze B2, MinIO and others.
Prepared machines are packed into it, and new machines load them from there. It also holds the work
saved from [machines that run out of time](../machines-plugin/README.md#machines-that-run-out-of-time).

```text
bcode s3-store login https://ACCOUNT.r2.cloudflarestorage.com/BUCKET
bcode s3-store logout      # forgets the bucket and its key here; the files stay
```

`login` asks for an access key and tries it. It also asks for the address when you leave it out. The key needs to read, write and delete objects in this
bucket, on Amazon S3 also to list it (`s3:ListBucket`), and nothing else. Without that permission,
Amazon S3 answers 403 instead of 404 for a file that is not there yet, so `login` refuses the key.
Without a terminal, name the address, and give the key's ID and its secret as two lines of standard
input. `--region` is needed only where the address does not show it and it is not `us-east-1`. R2 needs none.

* **Keep the bucket private.** What is packed may hold your code. Machines never get the key, only
  links to single files that expire.
* The key is in `s3-store.json` in Bcode's configuration directory, which only you can read. It is not
  part of what machines inherit.
* Publishing shared layer indexes requires strong ETags and conditional `PUT` support
  (`If-Match` and `If-None-Match`). The plugin signs the condition and never retries without it.
* Requests go through the installed `curl`.

For Cloudflare R2: create a bucket, then an R2 API token with *Object Read & Write* for that bucket
only. The page then shows the access key and the address to which you add the bucket's name.

For Amazon S3, the address is `https://BUCKET.s3.REGION.amazonaws.com`; `s3://BUCKET` is not accepted.
