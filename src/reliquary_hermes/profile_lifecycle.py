"""Keep Reliquary registration attached to the Hermes profile lifecycle."""

from pathlib import Path
from tempfile import TemporaryDirectory
from uuid import uuid4

from .native_host import packaged_host_path
from .settings import _owner_config, _state_dir, ensure_setup_token, profile_home, profile_setup_lock
from .setup import _assignment_paths, _disk_switch_status, _host_setup, _owner_report, _read_optional
from .validation import decode, identifier, require


def _owners(state):
    owners = _read_optional(state / "owners.json")
    return _owner_config(owners, verify_files=False) if owners else owners


def profile_created(hermes_home):
    """Replace a cloned agent's copied registration before the provider starts."""
    from utils import atomic_json_write

    home = profile_home(hermes_home)
    state = _state_dir(home)
    if not _owners(state).get("persistent_agent"):
        return
    with profile_setup_lock(home):
        owners = _owners(state)
        if not owners.get("persistent_agent") or Path(owners["agent_home"]) == home:
            return
        saved = _read_optional(state / "provider.json")
        binary = packaged_host_path(home, Path(saved["binary"]) if saved else None, setup=True)
        topology = _disk_switch_status(home, binary)
        assignments = _assignment_paths(topology["owners"]) if topology else owners
        with TemporaryDirectory(prefix=".reliquary-clone-", dir=home) as temporary:
            staging = Path(temporary) / "registration"
            staging.mkdir()
            rel = staging / "agent.rel"
            created = decode(_host_setup(
                home, binary, "setup-create", {"role": "main_rel", "path": str(rel)},
            ).stdout)
            _owner_report(created)
            require(created["accepted"] and created["opened"] and created["owner_id"],
                    "owner_created_unverified")
            profile_id = "hermes-" + uuid4().hex
            registered = {
                "profile_id": profile_id,
                "principal_id": profile_id + "-operator",
                "main_rel": str(state / rel.name),
                "active_phy": assignments["active_phy"],
                "projects": assignments["projects"],
                "persistent_agent": True,
                "agent_home": str(home),
                "shared_phy": True,
            }
            _owner_config(registered, verify_files=False)
            atomic_json_write(staging / "owners.json", registered, mode=0o600, fsync_dir=True)
            atomic_json_write(staging / "provider.json", {"binary": str(binary)}, mode=0o600, fsync_dir=True)
            # All entries moved aside here are copies in the newly created profile.
            copied = Path(temporary) / "copied"
            state.rename(copied)
            try:
                ensure_setup_token(home, renew=True)
                staging.rename(state)
            except BaseException:
                copied.rename(state)
                raise


def profile_renamed(old_name, hermes_home):
    """Relocate local paths while the native registry keeps its owner IDs."""
    from utils import atomic_json_write

    home = profile_home(hermes_home)
    state = _state_dir(home)
    if not _owners(state).get("persistent_agent"):
        return
    previous = home.with_name(identifier(old_name))

    def relocate(value):
        path = Path(value)
        return str(home / path.relative_to(previous)) if path.is_relative_to(previous) else value

    with profile_setup_lock(home):
        owners = _owners(state)
        if not owners.get("persistent_agent") or Path(owners["agent_home"]) != previous:
            return
        for role in ("main_rel", "active_phy"):
            owners[role] = relocate(owners[role])
        owners["projects"] = {project: relocate(path) for project, path in owners["projects"].items()}
        owners["agent_home"] = str(home)
        provider_path = state / "provider.json"
        provider = _read_optional(provider_path)
        if provider:
            provider["binary"] = relocate(provider["binary"])
            atomic_json_write(provider_path, provider, mode=0o600, fsync_dir=True)
        atomic_json_write(state / "owners.json", owners, mode=0o600, fsync_dir=True)
