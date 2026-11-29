import base64
import datetime
import json
import logging
import os
import random
import sys
import time
from urllib.parse import quote

import requests
from cryptography.hazmat.primitives import serialization
from cryptography.hazmat.primitives.asymmetric.x25519 import X25519PrivateKey
from tenacity import retry, retry_if_exception, stop_after_attempt, wait_exponential

NUM_ACCOUNTS = int(os.environ.get("NUM_WARP_ACCOUNTS", 2))
ENDPOINTS_PER_ACCOUNT = int(os.environ.get("ENDPOINTS_PER_ACCOUNT", 25))
MTU = 1280

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
PARENT_DIR = os.path.dirname(SCRIPT_DIR)
OUTPUT_PATHS = [
    os.path.join(PARENT_DIR, "sub", "v2rayng-wg.txt"),
    os.path.join(PARENT_DIR, "sub", "exclave-wg.txt"),
]

CLOUDFLARE_PUBLIC_KEY = "bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo="
DNS_SERVERS = "1.1.1.1,1.0.0.1,8.8.8.8,8.8.4.4,2606:4700:4700::1111"

ipv4_prefixes = ["8.6.112.", "8.34.70.", "162.159.195.", "188.114.96.", "188.114.97."]

ports_str = os.environ.get(
    "AVAILABLE_PORTS",
    "500 854 859 864 878 880 890 891 894 903 908 928 934 939 942 943 945 946 955 968 987 988 1002 1010 1014 1018 1070 1074 1180 1387 1701 1843 2371 2408 2506 3138 3476 3581 3854 4177 4198 4233 4500 5279 5956 7103 7152 7156 7281 7559 8319 8742 8854 8886",
)
available_ports = [int(p) for p in ports_str.split()]

logging.basicConfig(
    level=logging.INFO,
    format="%(asctime)s [%(levelname)s] %(message)s",
    handlers=[logging.StreamHandler(sys.stdout)],
)
logger = logging.getLogger(__name__)


class RateLimitError(Exception):
    pass


def byte_to_base64(myb):
    return base64.b64encode(myb).decode("utf-8")


def generate_public_key(key_bytes):
    private_key = X25519PrivateKey.from_private_bytes(key_bytes)
    public_key = private_key.public_key()
    return public_key.public_bytes(
        encoding=serialization.Encoding.Raw,
        format=serialization.PublicFormat.Raw,
    )


def generate_private_key():
    private_key = X25519PrivateKey.generate()
    private_bytes = private_key.private_bytes(
        encoding=serialization.Encoding.Raw,
        format=serialization.PrivateFormat.Raw,
        encryption_algorithm=serialization.NoEncryption(),
    )
    key = list(private_bytes)
    key[0] &= 248
    key[31] &= 127
    key[31] |= 64
    return bytes(key)


def should_retry(exception):
    if isinstance(exception, RateLimitError):
        return True
    if isinstance(exception, requests.exceptions.HTTPError):
        if 500 <= exception.response.status_code < 600:
            return True
    return False


def log_before_sleep(retry_state):
    exc = retry_state.outcome.exception()
    if isinstance(exc, requests.exceptions.HTTPError):
        status_code = exc.response.status_code if exc.response is not None else "N/A"
        logger.warning(f"Retrying due to HTTP {status_code} error: {exc}")
    elif isinstance(exc, RateLimitError):
        logger.warning("Retrying due to Cloudflare rate limiting (429)")
    else:
        logger.warning(f"Retrying due to exception: {exc}")


@retry(
    stop=stop_after_attempt(6),
    wait=wait_exponential(multiplier=1, min=5, max=60),
    retry=retry_if_exception(should_retry),
    reraise=True,
    before_sleep=log_before_sleep,
)
def register_key_on_CF(pub_key):
    logger.info(f"Registering public key: {pub_key[:10]}...")
    try:
        url = "https://api.cloudflareclient.com/v0a4005/reg"
        install_id = base64.b64encode(os.urandom(12)).decode("utf-8")
        fcm_token = (
            f"{install_id}:APA91b{base64.b64encode(os.urandom(138)).decode('utf-8')}"
        )
        body = {
            "key": pub_key,
            "install_id": install_id,
            "fcm_token": fcm_token,
            "warp_enabled": True,
            "tos": datetime.datetime.now(datetime.timezone.utc)
            .isoformat()
            .replace("+00:00", "Z"),
            "type": "Android",
            "model": "PC",
            "locale": "en_US",
        }
        headers = {
            "Content-Type": "application/json; charset=UTF-8",
            "Host": "api.cloudflareclient.com",
            "Connection": "Keep-Alive",
            "Accept-Encoding": "gzip",
            "User-Agent": "okhttp/3.12.1",
        }
        time.sleep(random.uniform(1.5, 2.5))
        with requests.post(
            url, data=json.dumps(body), headers=headers, timeout=25
        ) as r:
            if r.status_code == 429:
                retry_after = r.headers.get("Retry-After")
                wait_time = int(retry_after) if retry_after else 15
                logger.warning(f"Rate limit hit. Waiting {wait_time}s.")
                time.sleep(wait_time)
                raise RateLimitError("Rate limit exceeded")
            r.raise_for_status()
            return r
    except requests.exceptions.Timeout:
        raise requests.exceptions.RequestException("API request timed out")
    except requests.exceptions.RequestException as e:
        logger.error(f"Failed to connect to Cloudflare API: {e}")
        raise


def reserved_to_decimal(client_id):
    if isinstance(client_id, (list, tuple)):
        return ",".join(str(int(b)) for b in client_id)
    raw = base64.b64decode(client_id + "=" * (-len(client_id) % 4))
    return ",".join(str(b) for b in raw)


def register_account():
    priv_bytes = generate_private_key()
    priv_string = byte_to_base64(priv_bytes)
    pub_string = byte_to_base64(generate_public_key(priv_bytes))

    result = register_key_on_CF(pub_string)
    if not result or result.status_code != 200:
        logger.error(f"API failed: {result.status_code if result else 'N/A'}")
        sys.exit(1)

    resp = result.json()
    config_data = resp.get("config", {})
    client_id = config_data.get("client_id")
    addresses = config_data.get("interface", {}).get("addresses", {})

    if not client_id:
        logger.error("Could not find 'client_id' in API response.")
        sys.exit(1)

    return {
        "private_key": priv_string,
        "reserved": reserved_to_decimal(client_id),
        "v4": addresses.get("v4") or "172.16.0.2",
        "v6": addresses.get("v6"),
    }


def generate_endpoint(used):
    while True:
        endpoint = (
            f"{random.choice(ipv4_prefixes)}{random.randint(1, 254)}",
            random.choice(available_ports),
        )
        if endpoint not in used:
            used.add(endpoint)
            return endpoint


def build_config_uri(account, server, port, index):
    address = f"{account['v4']}/32"
    if account["v6"]:
        address += f",{account['v6']}/128"
    return (
        f"wireguard://{quote(account['private_key'], safe='')}@{server}:{port}"
        f"?address={address}"
        f"&reserved={account['reserved']}"
        f"&publickey={quote(CLOUDFLARE_PUBLIC_KEY, safe='/=')}"
        f"&dns={DNS_SERVERS}"
        f"&mtu={MTU}"
        f"#NiREvil-{index}"
    )


def main():
    configs = []
    used_endpoints = set()
    index = 1

    for _ in range(NUM_ACCOUNTS):
        account = register_account()
        logger.info(f"Registered account with reserved: {account['reserved']}")
        for _ in range(ENDPOINTS_PER_ACCOUNT):
            server, port = generate_endpoint(used_endpoints)
            configs.append(build_config_uri(account, server, port, index))
            index += 1

    content = "\n".join(configs) + "\n"
    for path in OUTPUT_PATHS:
        try:
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(content)
            logger.info(f"Wrote {len(configs)} configs to {path}")
        except OSError as e:
            logger.error(f"Error writing output {path}: {e}")
            sys.exit(1)


if __name__ == "__main__":
    main()
