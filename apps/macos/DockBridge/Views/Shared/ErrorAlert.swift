import SwiftUI

struct ErrorAlertModifier: ViewModifier {
    @Binding var message: String?
    var onDismiss: (() -> Void)?

    func body(content: Content) -> some View {
        content.alert(
            "Error",
            isPresented: Binding(
                get: { message != nil },
                set: { if !$0 { dismiss() } }
            ),
            actions: {
                Button(String(localized: "OK"), role: .cancel) {
                    dismiss()
                }
            },
            message: {
                Text(message ?? "")
            }
        )
    }

    private func dismiss() {
        if let onDismiss {
            onDismiss()
        } else {
            message = nil
        }
    }
}

extension View {
    func errorAlert(message: Binding<String?>, onDismiss: (() -> Void)? = nil) -> some View {
        modifier(ErrorAlertModifier(message: message, onDismiss: onDismiss))
    }
}
