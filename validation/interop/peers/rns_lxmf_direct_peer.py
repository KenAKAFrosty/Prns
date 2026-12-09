import os
import pathlib
import sys
import time

import LXMF
import RNS
from rns_protocol_evidence import start_reference_reticulum


EXPECTED_FROM_PRNS = b"rust-to-python"
SENT_FROM_STOCK = b"python-to-rust"
PEER_SECRET = bytes([0x52]) * 64
FAILED_STATES = (
    LXMF.LXMessage.FAILED,
    LXMF.LXMessage.REJECTED,
    LXMF.LXMessage.CANCELLED,
)


def configuration(port):
    return (
        "[reticulum]\n"
        "enable_transport = No\n"
        "share_instance = No\n"
        "panic_on_interface_error = No\n"
        "[logging]\n"
        "loglevel = 2\n"
        "[interfaces]\n"
        "[[LXMF TCP Server]]\n"
        "type = TCPServerInterface\n"
        "enabled = Yes\n"
        "listen_ip = 127.0.0.1\n"
        f"listen_port = {port}\n"
    )


def main():
    port = int(os.environ["PRNS_LXMF_PORT"])
    config_dir = pathlib.Path(os.environ["PRNS_LXMF_CONFIG_DIR"])
    config_dir.mkdir()
    config_dir.joinpath("config").write_text(configuration(port), encoding="utf-8")
    start_reference_reticulum(configdir=config_dir, loglevel=RNS.LOG_ERROR)
    router = LXMF.LXMRouter(
        storagepath=str(config_dir / "lxmf"),
        autopeer=False,
        enforce_stamps=False,
    )
    delivery = router.register_delivery_identity(
        RNS.Identity.from_bytes(PEER_SECRET),
        display_name="Stock LXMF",
        stamp_cost=None,
    )
    state = {"prns": None, "outbound": None, "received": False, "failure": None}

    def received(message):
        if message.title != b"Rust" or message.content != EXPECTED_FROM_PRNS:
            state["failure"] = f"unexpected Prns message {message.title!r} {message.content!r}"
        elif not message.signature_validated:
            state["failure"] = f"Prns signature not validated: {message.unverified_reason!r}"
        else:
            state["received"] = True

    class PrnsSeeker:
        aspect_filter = "lxmf.delivery"

        def received_announce(self, destination_hash, announced_identity, app_data):
            del app_data
            if state["prns"] is not None or destination_hash == delivery.hash:
                return
            remote = RNS.Destination(
                announced_identity,
                RNS.Destination.OUT,
                RNS.Destination.SINGLE,
                "lxmf",
                "delivery",
            )
            if remote.hash != destination_hash:
                state["failure"] = "Prns lxmf.delivery announce did not match its identity"
                return
            state["prns"] = remote

    router.register_delivery_callback(received)
    RNS.Transport.register_announce_handler(PrnsSeeker())
    print(f"LXMF_DIRECT_PEER_UP {delivery.hash.hex()}", flush=True)
    deadline = time.monotonic() + 40
    while time.monotonic() < deadline:
        if state["failure"] is not None:
            raise RuntimeError(state["failure"])
        router.announce(delivery.hash)
        if state["prns"] is not None and state["outbound"] is None:
            state["outbound"] = LXMF.LXMessage(
                state["prns"],
                delivery,
                content=SENT_FROM_STOCK,
                title=b"Python",
                desired_method=LXMF.LXMessage.DIRECT,
            )
            router.handle_outbound(state["outbound"])
        outbound = state["outbound"]
        if outbound is not None and outbound.state in FAILED_STATES:
            raise RuntimeError(f"stock LXMF outbound ended in state {outbound.state}")
        delivered = outbound is not None and outbound.state == LXMF.LXMessage.DELIVERED
        if state["received"] and delivered:
            print("STOCK_LXMF_DIRECT_OK received=verified outbound=delivered", flush=True)
            time.sleep(1)
            return 0
        time.sleep(0.4)
    raise RuntimeError(f"LXMF exchange did not complete state={state!r}")


if __name__ == "__main__":
    sys.exit(main())
