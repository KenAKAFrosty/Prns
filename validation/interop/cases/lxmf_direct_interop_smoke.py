from pathlib import Path

from validation.interop.harness import (
    InteropCase,
    PeerSpec,
    PortLease,
    cargo_example,
    case_main,
    environment,
    reference_python,
)


ROOT = Path(__file__).resolve().parents[3]
STOCK_PEER = ROOT / "validation/interop/peers/rns_lxmf_direct_peer.py"
SUCCESS = "PASS: stock LXMF and prns-lxmf each delivered, verified and proved a DIRECT message"


def run() -> None:
    python = reference_python("LXMF_SMOKE_PYTHON")
    candidate = cargo_example(
        ROOT / "prns-lxmf/service/Cargo.toml",
        "live_tcp_peer",
        features=("tokio-host",),
    )
    with PortLease() as port, InteropCase() as case:
        stock = case.start_reference_rns(
            PeerSpec(
                "stock LXMF peer",
                (str(python), str(STOCK_PEER)),
                environment(
                    {
                        "PRNS_LXMF_PORT": port.port,
                        "PRNS_LXMF_CONFIG_DIR": case.work / "stock-lxmf",
                    }
                ),
            ),
            port,
        )
        case.wait_for(stock, "LXMF_DIRECT_PEER_UP", 10)
        prns = case.start(
            PeerSpec(
                "prns-lxmf peer",
                (str(candidate),),
                environment({"PRNS_LXMF_TCP_TARGET": f"127.0.0.1:{port.port}"}),
            )
        )
        case.wait_for_all(
            [
                (stock, "STOCK_LXMF_DIRECT_OK received=verified outbound=delivered"),
                (prns, "PRNS_LXMF_LIVE_OK inbound=verified outbound=proof"),
            ],
            45,
        )


if __name__ == "__main__":
    raise SystemExit(case_main(run, SUCCESS))
