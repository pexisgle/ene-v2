//! Why the host refused something, in the words of the window.

use ene_rpc as w;

/// Why something failed on this device, in the person's words. It is the context
/// of the error it explains.
#[derive(Debug)]
pub(crate) struct Said(pub &'static str);

impl std::fmt::Display for Said {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

/// Explains a failure. The host's own English never reaches the screen, so a
/// reason this build does not know reads as a plain failure.
pub(crate) fn explained(error: &anyhow::Error) -> &'static str {
    if let Some(Said(why)) = error.downcast_ref() {
        return why;
    }
    let refused = error.downcast_ref::<connectrpc::ConnectError>();
    explain(refused.map_or(w::ErrorReason::Unspecified, w::error_reason))
}

pub(crate) fn explain(reason: w::ErrorReason) -> &'static str {
    use w::ErrorReason as R;
    match reason {
        R::ChangedElsewhere => "ほかの端末で変更されました。開き直してから保存してください。",
        R::CompanionTalking => "会話中のため削除できません。返事が終わってから削除してください。",
        R::CompanionWorking => {
            "作業中のため削除できません。作業が終わるのを待つか、チャットで作業を止めるよう伝えてから削除してください。"
        }
        R::NameRequired => "名前を入力してください。",
        R::InvalidEndpoint => {
            "URL を確認してください。HTTPS またはローカルの HTTP を指定し、クエリや # 以降は除いてください。"
        }
        R::IncompleteConnection => "接続方式に必要な項目を入力してください。",
        R::ProfileTooLarge => "性格の設定は 16 KiB 以内に収めてください。",
        R::InvalidCompanion => "姿と声の値を確認してください。",
        R::ModelRequired => "モデルを選んでください。",
        R::ProviderNotFound => "接続先が見つかりません。選び直してください。",
        R::InvalidRule => "ルールを適用する操作を、空白を含めずに入力してください。",
        R::KeychainUnavailable => {
            "OS のキーチェーンを使えないため API キーを保存できません。キーチェーンを有効にするか、環境変数で指定してください。"
        }
        R::InvalidPlugin => {
            "フォルダーに正しい plugin.json がないか、展開できないファイルが含まれています。"
        }
        R::PluginTooLarge => "プラグインが大きすぎます（32 MiB まで）。",
        R::ProviderRejectedCredentials => {
            "接続先に API キーを断られました。キーを確認してください。"
        }
        R::ProviderDenied => "接続先で使う権限がありません。",
        R::ProviderRateLimited => "接続先の利用上限に達しました。しばらくしてから試してください。",
        R::ProviderRejectedRequest => "接続先に断られました。モデルと詳細設定を確認してください。",
        R::ProviderHasNoModel => "接続先にそのモデルがありません。",
        R::ProviderUnavailable => "接続先につながりません。",
        R::Cancelled => "キャンセルしました。",
        R::ChecksumMismatch => {
            "ダウンロードしたファイルが公開されているチェックサムと一致しません。もう一度お試しください。"
        }
        R::DiskFull => "ディスクの空き容量が足りません。",
        R::MemoryInsufficient => "この環境のメモリでは選んだモデルを動かせません。",
        R::DownloadUnreachable => {
            "ダウンロード先に接続できません。ネットワークを確認して、もう一度お試しください。"
        }
        R::ServerStartFailed => {
            "ローカルサーバーを起動できませんでした。メモリが足りない可能性があります。"
        }
        R::Busy => "ほかのダウンロードが終わるまでお待ちください。",
        R::NoPrebuiltServer => {
            "この環境向けのビルド済みサーバーがありません。ENE_HOST_LLAMA_SERVER などの環境変数でサーバーを指定してください。"
        }
        R::InstallFailed => "モデルの準備に失敗しました。ホストのログを確認してください。",
        R::ModelUnassigned => {
            "この役割のモデルがありません。設定の「モデル割り当て」で選んでください。"
        }
        R::ProviderDisabled => "接続先が無効になっています。設定で有効にしてください。",
        R::ContextExceeded => {
            "内容がモデルの扱える長さを超えました。より長い文脈を扱えるモデルを割り当ててください。"
        }
        R::ToolRoundsSpent => {
            "操作の回数が上限に達したため止めました。途中までの操作は反映されている場合があります。"
        }
        R::CallAsText => {
            "モデルが操作の指示を正しい形式で出せませんでした。別のモデルを試してください。"
        }
        R::InvalidValue => {
            "使えない値があります。数の範囲、JSON の形、名前に使える文字を確認してください。"
        }
        R::Unspecified => "操作に失敗しました。",
    }
}

#[cfg(test)]
mod tests {
    use super::{Said, explained, w};
    use anyhow::Context as _;

    #[test]
    fn a_refusal_is_explained_by_its_reason_and_never_in_the_hosts_words() {
        let refused = |reason: w::ErrorReason| {
            let detail = w::ErrorDetail {
                reason: reason.into(),
                ..Default::default()
            };
            connectrpc::ConnectError::invalid_argument("name required").with_detail(
                connectrpc::ErrorDetail::from_message(w::ERROR_DETAIL, &detail),
            )
        };
        let shown = |error: connectrpc::ConnectError| explained(&error.into());
        assert_eq!(
            shown(refused(w::ErrorReason::NameRequired)),
            "名前を入力してください。"
        );
        assert_eq!(
            shown(refused(w::ErrorReason::Unspecified)),
            "操作に失敗しました。"
        );
        assert_eq!(
            shown(connectrpc::ConnectError::invalid_argument("name required")),
            "操作に失敗しました。"
        );
    }

    #[test]
    fn a_failure_on_this_device_keeps_the_words_it_was_given() {
        let missing: Result<(), _> = Err(std::io::Error::other("os error 2"));
        let error = missing.context(Said("ファイルを読めません。")).unwrap_err();
        assert_eq!(explained(&error), "ファイルを読めません。");
    }
}
