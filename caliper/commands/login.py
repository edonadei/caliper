import webbrowser
from enum import Enum
from typing import Annotated

import typer

from caliper.chatgpt import ChatGPTLoginError, chatgpt_account
from caliper.commands.diagnosis import CannotRun, console, fail


class Provider(str, Enum):
    CHATGPT = "chatgpt"


ProviderArgument = Annotated[Provider, typer.Argument(help="What to sign in to")]


def login_cmd(provider: ProviderArgument) -> None:
    """Sign caliper in to ChatGPT, so codex runs use your plan (docs/backends.md)."""

    def open_browser(url: str) -> None:
        msg = (
            "Opening your browser to sign in with ChatGPT.\nIf it doesn't open, visit:"
        )
        console.print(msg)
        console.print(f"  {url}", soft_wrap=True, markup=False, highlight=False)
        webbrowser.open(url)

    try:
        email = chatgpt_account().sign_in(open_browser)
    except ChatGPTLoginError as exc:
        fail(CannotRun(str(exc)))
    console.print(f"Signed in as {email}. Codex runs now use your ChatGPT plan.")


def logout_cmd(provider: ProviderArgument) -> None:
    """Revoke caliper's ChatGPT login and forget it."""
    account = chatgpt_account()
    if not account.signed_in:
        console.print("Not signed in to ChatGPT.")
    elif account.sign_out():
        msg = "Signed out of ChatGPT. Codex runs use your Codex CLI login again."
        console.print(msg)
    else:
        msg = "Signed out here, but OpenAI did not confirm it revoked the session. Disconnect Caliper in your ChatGPT settings to be sure. Codex runs use your Codex CLI login again."
        console.print(msg, soft_wrap=True)
