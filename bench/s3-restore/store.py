#!/usr/bin/env python3
"""Move a packed snapshot from a machine without credentials to S3, with signed URLs.

On the machine with credentials (boto3):
  store.py begin BUCKET PREFIX SIZE > parts.json    begin an upload of SIZE bytes as PREFIX/data
On the machine with the files:
  store.py put parts.json DIR > etags.json
On the machine with credentials:
  store.py finish parts.json etags.json > urls.json  what `fcvm snapshot run --from` reads

The files with URLs let whoever has them read or write the objects until the signature ends.
"""

import concurrent.futures
import json
import os
import subprocess
import sys

PART = 64 << 20
HOURS = 6


def client():
    import boto3
    from botocore.config import Config

    region = os.environ["BUCKET_REGION"]
    # The regional name: the global one redirects, and a signature is for one host.
    return boto3.client(
        "s3",
        region_name=region,
        endpoint_url=f"https://s3.{region}.amazonaws.com",
        config=Config(signature_version="s3v4", s3={"addressing_style": "virtual"}),
    )


def begin(bucket, prefix, size):
    s3, key = client(), f"{prefix}/data"
    upload = s3.create_multipart_upload(Bucket=bucket, Key=key)["UploadId"]
    names = {"Bucket": bucket, "Key": key, "UploadId": upload}

    def sign(call, **params):
        return s3.generate_presigned_url(call, Params=params, ExpiresIn=HOURS * 3600)

    count = -(-int(size) // PART)
    parts = [sign("upload_part", PartNumber=at + 1, **names) for at in range(count)]
    manifest = sign("put_object", Bucket=bucket, Key=f"{prefix}/manifest")
    print(json.dumps({"names": names, "parts": parts, "manifest": manifest}))


def put(parts, directory):
    plan = json.load(open(parts))

    def curl(url, *source, data=None):
        # The URL is a credential, so it goes in on stdin and not as an argument.
        config = f'url = "{url}"\n'
        read, write = os.pipe()
        os.write(write, config.encode())
        os.close(write)
        done = subprocess.run(
            ["curl", "-sSf", "--retry", "5", "-K", f"/dev/fd/{read}", "-D", "-", "-o", "/dev/null", *source],
            input=data, capture_output=True, pass_fds=[read], check=False,
        )
        os.close(read)
        if done.returncode:
            sys.exit(f"curl: exit {done.returncode}")
        heads = done.stdout.decode().lower().splitlines()
        return next(line.split(":", 1)[1].strip() for line in heads if line.startswith("etag:"))

    def part(at):
        with open(f"{directory}/data", "rb") as data:
            data.seek(at * PART)
            return curl(plan["parts"][at], "-X", "PUT", "--data-binary", "@-", "-H", "Content-Type:", data=data.read(PART))

    with concurrent.futures.ThreadPoolExecutor(32) as pool:
        etags = list(pool.map(part, range(len(plan["parts"]))))
    curl(plan["manifest"], "-T", f"{directory}/manifest")
    print(json.dumps(etags))


def finish(parts, etags):
    s3, names = client(), json.load(open(parts))["names"]
    done = [{"PartNumber": at + 1, "ETag": tag} for at, tag in enumerate(json.load(open(etags)))]
    s3.complete_multipart_upload(MultipartUpload={"Parts": done}, **names)
    bucket, prefix = names["Bucket"], names["Key"].removesuffix("/data")
    urls = {
        name: s3.generate_presigned_url(
            "get_object", Params={"Bucket": bucket, "Key": f"{prefix}/{name}"}, ExpiresIn=HOURS * 3600
        )
        for name in ("manifest", "data")
    }
    print(json.dumps(urls))


{"begin": begin, "put": put, "finish": finish}[sys.argv[1]](*sys.argv[2:])
