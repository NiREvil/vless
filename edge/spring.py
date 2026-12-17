import base64
import datetime
import hashlib
import json
import logging
import os
import random
import sys
import time

import requests
from cryptography import x509
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec
from tenacity import retry, retry_if_exception, stop_after_attempt, wait_exponential

logging.basicConfig(level=logging.INFO)
logger = logging.getLogger(__name__)

# Paths
script_directory = os.path.dirname(os.path.abspath(__file__))
main_directory = os.path.dirname(script_directory)
edge_directory = os.path.join(main_directory, "edge")
main_singbox_path = os.path.join(main_directory, "sing-box.json")
main_warp_path = os.path.join(main_directory, "warp.json")

# Hiddify share links: WARP over MASQUE, registered by the client itself,
# so no endpoint or key has to be generated here.
AETHER_LINKS = [
    "aether://?protocol=masque&handshake_via=DE#🇩🇪HandshakeDE",
    "aether://?protocol=wg-over-masque&nat64=NL#🇳🇱Gool_NL",
    "aether://?protocol=wg-over-masque&nat64=GB#🇬🇧Gool_GB",
    "aether://?protocol=wg-over-masque&nat64=FI#🇫🇮Gool_FI",
    "aether://?protocol=wg-over-masque&nat64=US#🇺🇸Gool_US",
    "aether://?protocol=wg-over-masque#Gool_Auto",
    "aether://?protocol=mim&nat64=GB#🇬🇧MiM_GB",
    "aether://?protocol=masque#MASQUE",
    "aether://?protocol=masque&transport=h2#MASQUE_H2",
]

# sing-box MASQUE, same shape as winterguard: fresh accounts each run,
# each account on two endpoints, all HTTP/2.
NUM_MASQUE_ACCOUNTS = int(os.environ.get("NUM_MASQUE_ACCOUNTS", 2))
MASQUE_ENDPOINTS = [
    {"name": "MASQUE-01", "server": "162.159.198.26", "port": 8095},
    {"name": "MASQUE-02", "server": "162.159.198.43", "port": 1701},
    {"name": "MASQUE-03", "server": "162.159.198.169", "port": 4443},
    {"name": "MASQUE-04", "server": "162.159.198.232", "port": 443},
]
# Cloudflare's fixed MASQUE edge public key (SPKI DER, base64).
MASQUE_PUBLIC_KEY = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEIaU7MToJm9NKp8YfGxR6r+/h4mcG7SxI8tsW8OR1A5tv/zCzVbCRRh2t87/kxnP6lAy0lkr7qYwu+ox+k3dr6w=="
MASQUE_SNI_POOL = [
    "www.cloudflare.com",
    "repo.steampowered.com",
    "profile.activision.com",
    "cdnjs.cloudflare.com",
    "speed.cloudflare.com",
    "www.microsoft.com",
    "www.speedtest.net",
    "www.deepseek.com",
    "www.oracle.com",
    "cloudflare.dev",
    "www.apple.com",
    "www.bing.com",
    "www.kimi.ai",
    "chess.com",
    "dynu.com",
    "visa.com",
    "tgju.org",
    "grok.com",
    "www.hku.hk",
    "www.visa.cn",
    "www.mit.edu",
    "www.ox.ac.uk",
    "hcaptcha.com",
    "www.um.edu.mo",
    "ws.chatgpt.com",
    "www.ntu.edu.sg",
    "chat.openai.com",
    "www.harvard.edu",
    "www.stanford.edu",
    "cdn.jsdelivr.net",
    "store.steampowered.com",
    "zt-masque.cloudflareclient.com",
    "consumer-masque.cloudflareclient.com",
]


class RateLimitError(Exception):
    pass


def should_retry(exception):
    if isinstance(exception, RateLimitError):
        return True
    if isinstance(exception, requests.exceptions.HTTPError):
        return 500 <= exception.response.status_code < 600
    return False


@retry(
    stop=stop_after_attempt(6),
    wait=wait_exponential(multiplier=1, min=5, max=60),
    retry=retry_if_exception(should_retry),
    reraise=True,
)
def register_key_on_cf(public_key_b64):
    url = "https://api.cloudflareclient.com/v0a4005/reg"
    install_id = base64.b64encode(os.urandom(12)).decode("utf-8")
    fcm_token = (
        f"{install_id}:APA91b{base64.b64encode(os.urandom(138)).decode('utf-8')}"
    )
    body = {
        "key": public_key_b64,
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
    with requests.post(url, data=json.dumps(body), headers=headers, timeout=25) as r:
        if r.status_code == 429:
            retry_after = r.headers.get("Retry-After")
            wait_time = int(retry_after) if retry_after else 15
            logger.warning(f"Rate limit hit. Waiting {wait_time}s.")
            time.sleep(wait_time)
            raise RateLimitError("Rate limit exceeded")
        r.raise_for_status()
        return r.json()


def register_masque_account():
    """Register a fresh MASQUE device; returns its key and tunnel addresses."""
    key = ec.generate_private_key(ec.SECP256R1())
    public_b64 = base64.b64encode(
        key.public_key().public_bytes(
            encoding=serialization.Encoding.DER,
            format=serialization.PublicFormat.SubjectPublicKeyInfo,
        )
    ).decode("utf-8")
    response = register_key_on_cf(public_b64)
    addresses = response.get("config", {}).get("interface", {}).get("addresses", {})
    v4, v6 = addresses.get("v4"), addresses.get("v6")
    if not v4 or not v6:
        raise RuntimeError("MASQUE registration response missing interface addresses")
    logger.info(f"Registered MASQUE account: {v4} / {v6}")
    return {"key": key, "ipv4": v4, "ipv6": v6}


def client_credentials(key):
    """Self-signed client certificate and key PEM lines for sing-box TLS."""
    now = datetime.datetime.now(datetime.timezone.utc)
    cert = (
        x509.CertificateBuilder()
        .subject_name(x509.Name([]))
        .issuer_name(x509.Name([]))
        .public_key(key.public_key())
        .serial_number(x509.random_serial_number())
        .not_valid_before(now - datetime.timedelta(days=1))
        .not_valid_after(now + datetime.timedelta(days=30))
        .sign(key, hashes.SHA256())
    )
    cert_pem = cert.public_bytes(serialization.Encoding.PEM).decode("utf-8")
    key_pem = key.private_bytes(
        encoding=serialization.Encoding.PEM,
        format=serialization.PrivateFormat.TraditionalOpenSSL,
        encryption_algorithm=serialization.NoEncryption(),
    ).decode("utf-8")
    return cert_pem.strip().splitlines(), key_pem.strip().splitlines()


def masque_endpoint(config, account, sni, pin):
    cert_lines, key_lines = client_credentials(account["key"])
    return {
        "type": "masque-client",
        "tag": config["name"],
        "server": config["server"],
        "server_port": config["port"],
        "protocol": "cf-connect-ip",
        "path": "/",
        "headers": {
            "Host": "cloudflareaccess.com",
            "cf-connect-proto": "cf-connect-ip",
            "pq-enabled": "false",
            "User-Agent": "",
        },
        "version": 2,
        "http2_connect_mode": "plain",
        "capsule_include_context_id": False,
        "tls": {
            "enabled": True,
            "server_name": sni,
            "client_certificate": cert_lines,
            "client_key": key_lines,
            "certificate_public_key_sha256": [pin],
        },
        "address": [f"{account['ipv4']}/32", f"{account['ipv6']}/128"],
        "mtu": 1280,
    }


# Function to generate Hiddify config
def export_Hiddify():
    config_prefix = "\n".join(AETHER_LINKS)
    formatted_time = datetime.datetime.now().strftime("%A, %d %b %Y, %H:%M")
    return config_prefix, formatted_time


# Function to export Sing-box config
def export_SingBox():
    template_path = os.path.join(edge_directory, "assets", "singbox-template.json")
    if not os.path.exists(template_path):
        raise FileNotFoundError(f"Template file not found at {template_path}")
    with open(template_path, "r") as f:
        data = json.load(f)

    accounts = [register_masque_account() for _ in range(NUM_MASQUE_ACCOUNTS)]
    per_account = len(MASQUE_ENDPOINTS) // NUM_MASQUE_ACCOUNTS
    snis = random.sample(MASQUE_SNI_POOL, len(MASQUE_ENDPOINTS))
    pin = base64.b64encode(
        hashlib.sha256(base64.b64decode(MASQUE_PUBLIC_KEY)).digest()
    ).decode("utf-8")

    tags = []
    for i, config in enumerate(MASQUE_ENDPOINTS):
        account = accounts[min(i // per_account, NUM_MASQUE_ACCOUNTS - 1)]
        endpoint = masque_endpoint(config, account, snis[i], pin)
        data["endpoints"].append(endpoint)
        tags.append(config["name"])
        logger.info(
            f"MASQUE endpoint {config['name']}: "
            f"{config['server']}:{config['port']} sni={snis[i]}"
        )

    data["outbounds"][0]["outbounds"].extend(tags)
    data["outbounds"][1]["outbounds"].extend(tags)

    with open(main_singbox_path, "w") as f:
        json.dump(data, f, indent=2)


# Main function
def main():
    try:
        formatted_time = datetime.datetime.now().strftime("%a, %H:%M:%S")
        config_prefix, _ = export_Hiddify()

        # Hiddify profile details
        title = (
            "//profile-title: base64:"
            + base64.b64encode("Freedom to Dream 🤍".encode()).decode("utf-8")
            + "\n"
        )
        update_interval = "//profile-update-interval: 8\n"
        expire = int(
            (datetime.datetime.now() + datetime.timedelta(days=365)).timestamp()
        )
        sub_info = f"//subscription-userinfo: upload = 800306368000; download = 2576980377600; total = 6012954214400; expire = {expire}\n"
        profile_web = "//profile-web-page-url: https://github.com/NiREvil/vless\n"
        last_modified = "//last update on: " + formatted_time + "\n"

        with open(main_warp_path, "w") as op:
            op.write(
                title
                + update_interval
                + sub_info
                + profile_web
                + last_modified
                + config_prefix
            )

        export_SingBox()

    except Exception as e:
        logger.error(f"An unexpected error occurred: {e}", exc_info=True)
        sys.exit(1)


if __name__ == "__main__":
    main()
