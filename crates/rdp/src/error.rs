//! 连接与会话错误 → 「连接失败详情」对话框要显示的中文文案。
//!
//! 每类错误给出稳定错误码、一句说明和一条排查建议，用户可以整段复制去问运维。

#[derive(Debug)]
pub enum SessionError {
    /// 主机名解析不了
    Dns { host: String, reason: String },
    /// TCP 连不上：端口不通、超时、网络不可达等
    Tcp {
        host: String,
        port: u16,
        source: std::io::Error,
    },
    /// TLS 握手失败
    Tls { reason: String },
    /// NLA（CredSSP）认证失败
    Auth { reason: String },
    /// 许可协商失败
    License { reason: String },
    /// RDP 协议协商/连接序列失败
    Protocol { reason: String },
    /// 已经连上，会话被服务端结束
    SessionEnded { reason: String },
}

/// 协议错误的错误码。会话据此认出「开了线路压缩之后协议出错」，好关掉压缩重连一次。
pub const PROTOCOL_FAILED: &str = "PROTOCOL-FAILED";

/// 详情页显示用的结构化结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailureDetail {
    pub code: &'static str,
    pub message: String,
    pub suggestion: &'static str,
}

/// 把会话错误归到六类里，其它情况保留原始信息而不是吞掉。
pub fn describe(error: &SessionError) -> FailureDetail {
    match error {
        SessionError::Dns { host, reason } => FailureDetail {
            code: "NET-DNS",
            message: format!("无法解析主机名 {host}（{reason}）。"),
            suggestion: "检查主机名拼写；先改用 IP 地址连一次；确认本机 DNS 或 hosts 配置。",
        },
        SessionError::Tcp { host, port, source } => match source.kind() {
            std::io::ErrorKind::ConnectionRefused => FailureDetail {
                code: "NET-REFUSED",
                message: format!("{host}:{port} 端口拒绝连接，远程桌面服务可能没有启动。"),
                suggestion: "在目标机上确认已开启「远程桌面」，且 3389 端口正在监听（可改端口，改了这里也要改）。",
            },
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => FailureDetail {
                code: "NET-TIMEOUT",
                message: format!("连接 {host}:{port} 超时，主机可能不在线或被防火墙拦下。"),
                suggestion: "确认主机已开机、IP 正确且与本机网络互通；检查目标机防火墙是否放行 3389 端口。",
            },
            std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable => {
                FailureDetail {
                    code: "NET-UNREACHABLE",
                    message: format!("到 {host} 的网络不可达。"),
                    suggestion: "先 ping 一次目标地址，确认本机网络与目标网段互通；挂了 VPN 时先确认路由。",
                }
            }
            // 对方接到 TCP 后没按 RDP 协议回一句就断开了（读超时/EOF）。常见于该主机没开
            // 远程桌面，或那个端口根本不是远程桌面服务——不能把底层英文原文透给用户。
            std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted => FailureDetail {
                code: "NET-CLOSED",
                message: format!("{host}:{port} 没有应答（可能没开远程桌面）"),
                suggestion: "确认目标机已开启「远程桌面」；端口（默认 3389）要对应远程桌面服务。",
            },
            _ => FailureDetail {
                code: "NET-OTHER",
                message: format!("连接 {host}:{port} 失败：{source}"),
                suggestion: "确认网络与 3389 端口可达后重试；持续失败请把本段文本发给运维。",
            },
        },
        SessionError::Tls { reason } => FailureDetail {
            code: "TLS-FAILED",
            message: format!("TLS 加密通道建立失败：{reason}。"),
            suggestion: "确认目标机启用了 TLS 版远程桌面；若证书不受信任，请先在目标机上更换或信任证书。",
        },
        SessionError::Auth { reason } => FailureDetail {
            code: "AUTH-FAILED",
            message: format!(
                "身份验证被拒绝（用户名或密码不正确，或该账户没有远程登录权限）。原始信息：{reason}。"
            ),
            suggestion: "核对用户名、密码与域；目标启用 NLA 时，凭据必须属于「允许通过远程桌面服务登录」的用户。",
        },
        SessionError::License { reason } => FailureDetail {
            code: "LICENSE-FAILED",
            message: format!("远程桌面许可协商失败：{reason}。"),
            suggestion: "确认目标机的远程桌面许可状态或宽限期；会话主机服务器需要有效的 CAL。",
        },
        SessionError::Protocol { reason } => FailureDetail {
            code: PROTOCOL_FAILED,
            message: format!("RDP 协议协商失败：{reason}。"),
            suggestion: "目标机的系统版本或安全设置可能不受支持；检查「仅允许运行网络级别身份验证的计算机连接」的设置。",
        },
        SessionError::SessionEnded { reason } => FailureDetail {
            code: "SESSION-ENDED",
            message: format!("会话已结束：{reason}。"),
            suggestion: "常见原因是别的管理员接管了会话，或目标机注销、重启；重新连接即可。",
        },
    }
}

/// 状态栏/剪贴板用的整段文本：错误码、说明、建议各一行。
impl std::fmt::Display for FailureDetail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "错误码：{}\n说明：{}\n建议：{}",
            self.code, self.message, self.suggestion
        )
    }
}

/// 把 ironrdp / 操作系统的错误链归到可读类别。
///
/// 连接与活动阶段的错误都是层层包裹的：先看链上有没有操作系统的 IO 错误（那才是「端口不通 /
/// 超时 / 解析不了」的依据），再看有没有 NLA 的 `sspi` 错误，最后按文案判断是不是 TLS。
/// 实在认不出来才落到「协议协商失败」，并且保留原始文案。
pub fn classify(host: &str, port: u16, error: &(dyn std::error::Error + 'static)) -> SessionError {
    let mut text = String::new();
    let mut current = Some(error);
    while let Some(node) = current {
        use std::fmt::Write as _;
        let _ = writeln!(text, "{node}");

        if let Some(io) = node.downcast_ref::<std::io::Error>() {
            let reason = io.to_string();
            // 解析失败在 Windows 上也是 IO 错误，但「主机名写错」和「端口不通」得区分开。
            if reason.to_lowercase().contains("lookup address")
                || reason.to_lowercase().contains("no such host")
            {
                return SessionError::Dns {
                    host: host.to_owned(),
                    reason,
                };
            }
            return SessionError::Tcp {
                host: host.to_owned(),
                port,
                source: std::io::Error::new(io.kind(), reason),
            };
        }

        if node.downcast_ref::<sspi::Error>().is_some() {
            return SessionError::Auth {
                reason: chain_text(error),
            };
        }

        current = node.source();
    }

    let lowered = text.to_lowercase();
    let reason = chain_text(error);
    if lowered.contains("tls") || lowered.contains("certificate") {
        SessionError::Tls { reason }
    } else {
        SessionError::Protocol { reason }
    }
}

/// 把整条错误链拼成一句原始信息：排查时要看协议库和操作系统到底说了什么，不做意译。
fn chain_text(error: &(dyn std::error::Error + 'static)) -> String {
    let mut parts = Vec::new();
    let mut current = Some(error);
    while let Some(node) = current {
        parts.push(node.to_string());
        current = node.source();
    }
    parts.join("：")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io_err(kind: std::io::ErrorKind) -> std::io::Error {
        std::io::Error::new(kind, "操作系统说的原因")
    }

    #[test]
    fn refused_port_is_classified_as_port_closed() {
        let detail = describe(&SessionError::Tcp {
            host: "192.0.2.10".to_owned(),
            port: 3389,
            source: io_err(std::io::ErrorKind::ConnectionRefused),
        });

        assert_eq!(detail.code, "NET-REFUSED");
        assert!(
            detail.message.contains("192.0.2.10:3389"),
            "实际：{}",
            detail.message
        );
        assert!(
            detail.message.contains("远程桌面服务"),
            "实际：{}",
            detail.message
        );
        assert!(
            detail.suggestion.contains("3389"),
            "实际：{}",
            detail.suggestion
        );
    }

    #[test]
    fn timeout_is_classified_as_timeout_not_as_wrong_password() {
        let detail = describe(&SessionError::Tcp {
            host: "10.0.0.9".to_owned(),
            port: 3389,
            source: io_err(std::io::ErrorKind::TimedOut),
        });

        assert_eq!(detail.code, "NET-TIMEOUT");
        assert!(detail.message.contains("超时"), "实际：{}", detail.message);
        assert!(
            !detail.message.contains("密码"),
            "超时不能暗示是密码问题：{}",
            detail.message
        );
    }

    #[test]
    fn unreachable_network_is_its_own_code() {
        let detail = describe(&SessionError::Tcp {
            host: "10.0.0.9".to_owned(),
            port: 3389,
            source: io_err(std::io::ErrorKind::NetworkUnreachable),
        });

        assert_eq!(detail.code, "NET-UNREACHABLE");
        assert!(
            detail.suggestion.contains("网络"),
            "实际：{}",
            detail.suggestion
        );
    }

    /// 对方接到 TCP 后没按 RDP 协议应答就断开（读超时/EOF）：要说人话、而且要短，
    /// 不能透出底层英文原文（如 not enough bytes）。
    #[test]
    fn a_peer_that_closes_without_an_rdp_answer_reads_as_chinese() {
        let detail = describe(&SessionError::Tcp {
            host: "192.168.200.103".to_owned(),
            port: 3389,
            source: io_err(std::io::ErrorKind::UnexpectedEof),
        });

        assert_eq!(detail.code, "NET-CLOSED");
        assert!(
            detail.message.contains("没有应答"),
            "实际：{}",
            detail.message
        );
        assert!(
            detail.message.chars().count() <= 40,
            "要精简易懂：{}",
            detail.message
        );
        assert!(
            !detail.message.contains("not enough bytes"),
            "不能把底层英文原文透给用户：{}",
            detail.message
        );
    }

    #[test]
    fn unknown_io_error_keeps_the_operating_system_message() {
        let detail = describe(&SessionError::Tcp {
            host: "h".to_owned(),
            port: 3389,
            source: io_err(std::io::ErrorKind::Other),
        });

        assert_eq!(detail.code, "NET-OTHER");
        assert!(
            detail.message.contains("操作系统说的原因"),
            "不能丢掉原始原因：{}",
            detail.message
        );
    }

    /// 构造一层包裹，模拟 ironrdp 把底层错误包起来之后的样子。
    #[derive(Debug)]
    struct Wrapped {
        message: String,
        source: Option<Box<dyn std::error::Error>>,
    }

    impl Wrapped {
        fn new(message: &str) -> Self {
            Self {
                message: message.to_owned(),
                source: None,
            }
        }
        fn with<E: std::error::Error + Send + Sync + 'static>(message: &str, source: E) -> Self {
            Self {
                message: message.to_owned(),
                source: Some(Box::new(source)),
            }
        }
    }

    impl std::fmt::Display for Wrapped {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.message)
        }
    }

    impl std::error::Error for Wrapped {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.source.as_deref()
        }
    }

    #[test]
    fn io_error_hidden_in_the_chain_is_reported_as_a_network_failure() {
        let error = Wrapped::with("TCP connect", io_err(std::io::ErrorKind::ConnectionRefused));
        let classified = classify("192.0.2.10", 3389, &error);

        assert_eq!(describe(&classified).code, "NET-REFUSED");
        match classified {
            SessionError::Tcp { host, port, .. } => {
                assert_eq!(host, "192.0.2.10");
                assert_eq!(port, 3389);
            }
            other => panic!("应归成 TCP 连接失败，实际 {other:?}"),
        }
    }

    #[test]
    fn name_lookup_failure_is_reported_as_dns_not_as_a_closed_port() {
        let lookup = std::io::Error::other("failed to lookup address information: no such host");
        let error = Wrapped::with("TCP connect", lookup);

        assert_eq!(describe(&classify("win10-x", 3389, &error)).code, "NET-DNS");
    }

    #[test]
    fn credssp_error_hidden_in_the_chain_is_an_authentication_failure() {
        let sspi = sspi::Error::new(
            sspi::ErrorKind::LogonDenied,
            "the credentials were rejected by the server",
        );
        let error = Wrapped::with("CredSSP authentication sequence", sspi);

        assert_eq!(describe(&classify("h", 3389, &error)).code, "AUTH-FAILED");
    }

    #[test]
    fn tls_wording_in_the_chain_is_a_tls_failure() {
        let error = Wrapped::new("TLS handshake alert: certificate not valid");

        assert_eq!(describe(&classify("h", 3389, &error)).code, "TLS-FAILED");
    }

    #[test]
    fn anything_unrecognised_falls_back_to_protocol_and_keeps_the_text() {
        let error = Wrapped::new("received unexpected negotiation packet");
        let detail = describe(&classify("h", 3389, &error));

        assert_eq!(detail.code, "PROTOCOL-FAILED");
        assert!(
            detail
                .message
                .contains("received unexpected negotiation packet"),
            "不能丢掉原始信息：{}",
            detail.message
        );
    }

    #[test]
    fn dns_failure_names_the_host() {
        let detail = describe(&SessionError::Dns {
            host: "win10-x".to_owned(),
            reason: "no such host".to_owned(),
        });

        assert_eq!(detail.code, "NET-DNS");
        assert!(
            detail.message.contains("win10-x"),
            "实际：{}",
            detail.message
        );
        assert!(
            detail.suggestion.contains("主机名"),
            "实际：{}",
            detail.suggestion
        );
    }

    #[test]
    fn auth_failure_mentions_credentials_and_nla() {
        let detail = describe(&SessionError::Auth {
            reason: "authentication rejected".to_owned(),
        });

        assert_eq!(detail.code, "AUTH-FAILED");
        assert!(
            detail.message.contains("用户名或密码"),
            "实际：{}",
            detail.message
        );
        assert!(
            detail.suggestion.contains("NLA"),
            "实际：{}",
            detail.suggestion
        );
    }

    #[test]
    fn every_category_has_a_distinct_code_and_a_suggestion() {
        let errors = [
            SessionError::Tls {
                reason: "x".to_owned(),
            },
            SessionError::License {
                reason: "x".to_owned(),
            },
            SessionError::Protocol {
                reason: "x".to_owned(),
            },
            SessionError::SessionEnded {
                reason: "x".to_owned(),
            },
        ];
        let mut codes: Vec<&str> = errors.iter().map(|e| describe(e).code).collect();
        for detail in errors.iter().map(describe) {
            assert!(!detail.message.is_empty(), "{} 缺少说明", detail.code);
            assert!(
                !detail.suggestion.is_empty(),
                "{} 缺少排查建议",
                detail.code
            );
        }
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), 4, "四类错误必须各有各的错误码：{codes:?}");
    }

    #[test]
    fn detail_renders_as_three_labelled_chinese_lines() {
        let detail = describe(&SessionError::Dns {
            host: "win10-x".to_owned(),
            reason: "no such host".to_owned(),
        });
        let text = detail.to_string();
        let lines: Vec<&str> = text.lines().collect();

        assert_eq!(lines.len(), 3, "实际输出：{text}");
        assert!(lines[0].starts_with("错误码："), "实际：{text}");
        assert!(lines[1].starts_with("说明："), "实际：{text}");
        assert!(lines[2].starts_with("建议："), "实际：{text}");
        assert!(!text.contains('{'), "不应泄露 Debug 结构：{text}");
    }
}
