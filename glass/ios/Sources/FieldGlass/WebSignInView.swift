// 見えない部品。Google やパスキーでのサインインのため、Cognito のサインイン画面を
// iOS のサインイン用ブラウザ（ASWebAuthenticationSession）で開き、戻り先の URL を Rust に返す。
//
// Rust から受け取るもの：
// - "request" … JSON {"id": 数, "url": 開く URL, "scheme": 戻り先のスキーム}。空なら何もしない。
//               id が変わったときだけ開く（同じ値が届き直しても開き直さない）。
// Rust へ知らせるもの：
// - "done" { id, url, cancelled } … 戻り先の URL。閉じられたときは cancelled が true、
//                                    開けなかったときは url が空。

#if canImport(UIKit)
import AuthenticationServices
import UIKit
import WhiskerModule

@objc(FieldWebSignInView)
public final class FieldWebSignInView: WhiskerUI<UIView>, ASWebAuthenticationPresentationContextProviding {
    private var session: ASWebAuthenticationSession?
    private var lastId: Double = -1

    @objc public override func createView() -> UIView {
        let view = UIView()
        view.isUserInteractionEnabled = false
        return view
    }

    func setRequest(_ value: String) {
        guard let data = value.data(using: .utf8),
              let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let id = (json["id"] as? NSNumber)?.doubleValue,
              id != lastId,
              let urlText = json["url"] as? String,
              let url = URL(string: urlText),
              let scheme = json["scheme"] as? String
        else { return }
        lastId = id
        start(id: id, url: url, scheme: scheme)
    }

    private func start(id: Double, url: URL, scheme: String) {
        session?.cancel()
        let handler: ASWebAuthenticationSession.CompletionHandler = { [weak self] callback, error in
            DispatchQueue.main.async {
                guard let self else { return }
                self.session = nil
                let cancelled = (error as? ASWebAuthenticationSessionError)?.code == .canceledLogin
                WhiskerCustomEvent.dispatch(
                    from: self,
                    name: "done",
                    params: [
                        "id": id,
                        "url": callback?.absoluteString ?? "",
                        "cancelled": cancelled,
                    ]
                )
            }
        }
        let next: ASWebAuthenticationSession
        if #available(iOS 17.4, *) {
            next = ASWebAuthenticationSession(url: url, callback: .customScheme(scheme), completionHandler: handler)
        } else {
            next = ASWebAuthenticationSession(url: url, callbackURLScheme: scheme, completionHandler: handler)
        }
        next.presentationContextProvider = self
        session = next
        if !next.start() {
            session = nil
            WhiskerCustomEvent.dispatch(
                from: self, name: "done", params: ["id": id, "url": "", "cancelled": false]
            )
        }
    }

    public func presentationAnchor(for session: ASWebAuthenticationSession) -> ASPresentationAnchor {
        if let window { return window }
        let windows = UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows)
        return windows.first(where: \.isKeyWindow) ?? windows.first ?? ASPresentationAnchor()
    }
}
#endif
