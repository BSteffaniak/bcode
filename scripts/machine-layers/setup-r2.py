#!/usr/bin/env python3
"""Finish setup on the maintainer's Mac. No credential values go in arguments or files."""
import getpass
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import webbrowser

REPO = 'BSteffaniak/bcode'
ENV = 'machine-base'


def main():
    if not sys.stdin.isatty():
        sys.exit('Run interactively from your terminal.')
    url = json.loads((Path.home()/'.config/bcode/s3-store.json').read_text())['address']
    match = re.fullmatch(r'https://([a-f0-9]{32})\.r2\.cloudflarestorage\.com/([a-z0-9-]+)', url)
    if not match:
        sys.exit('Expected a standard Cloudflare R2 bucket URL.')
    account, bucket = match.groups()
    endpoint = f'repos/{REPO}/environments/{ENV}'
    def api(path):
        return json.loads(subprocess.check_output(['gh', 'api', endpoint+path]))
    rules = api('/deployment-branch-policies')['branch_policies']
    if not api('')['deployment_branch_policy']['custom_branch_policies'] or [(r['type'], r['name']) for r in rules] != [('branch', 'master')]:
        sys.exit('Expected a master-only environment. Nothing uploaded.')
    print('Opening Cloudflare R2. Choose Create Account API token (or User API token).')
    print('Name: bcode-base-ci. Choose Object Read & Write, specific bucket only:', bucket)
    print('Choose a lifetime, then Create. Paste the two S3 values below, not the API token.')
    link = f'https://dash.cloudflare.com/{account}/r2/api-tokens'
    if not webbrowser.open(link):
        print(link)
    key = getpass.getpass('Access Key ID (hidden): ').strip()
    secret = getpass.getpass('Secret Access Key (hidden): ').strip()
    if not key or not secret:
        sys.exit('Cancelled.')
    env = dict(os.environ, AWS_ACCESS_KEY_ID=key, AWS_SECRET_ACCESS_KEY=secret, AWS_DEFAULT_REGION='auto', AWS_PAGER='')
    env.pop('AWS_SESSION_TOKEN', None)
    args = ['aws','s3api','--endpoint-url',url.rsplit('/',1)[0],'head-object','--bucket',bucket,'--key','packs/rust+bcode+bmux/index.json']
    if subprocess.run(args, env=env, capture_output=True).returncode:
        sys.exit('Could not read the pack index. Check bucket and key. Nothing uploaded.')
    for name, value in [('ACCESS_KEY_ID', key), ('SECRET_ACCESS_KEY', secret), ('URL', url)]:
        subprocess.run(['gh','secret','set','MACHINE_STORE_'+name,'-R',REPO,'--env',ENV],input=value.encode(),check=True)
    print('Saved. Starting the first refresh; the schedule checks every six hours.')
    subprocess.run(['gh','workflow','run','machine-base.yml','-R',REPO,'--ref','master'],check=True)
    webbrowser.open(f'https://github.com/{REPO}/actions/workflows/machine-base.yml')


if __name__ == '__main__':
    main()
