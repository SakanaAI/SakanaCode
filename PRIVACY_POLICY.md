# Sakana Code Privacy Policy

[English](PRIVACY_POLICY.md) | [日本語](PRIVACY_POLICY_JA.md)

Last updated: December 8, 2026

## 1. Scope of This Privacy Policy

This Privacy Policy explains how Sakana AI K.K. (“Sakana AI,” “we,” “our,” or
“us”) handles information in connection with Sakana Code, our desktop application
and command-line tool (“Sakana Code”). Sakana Code uses Sakana AI models to help you work
with your files and tools. The Sakana Code CLI can also be configured to use a model
provider of your choice.

Sakana Code runs on your device, but some features rely on network services. When
you ask a model to respond, Sakana Code sends a request to the model service. Signing
in, checking for updates, connecting Google Drive, sending usage data or
response ratings, and contacting support also involve network services.

This Privacy Policy covers Sakana Code itself. Information received by the Sakana AI
model API is governed by the
[Sakana AI API Platform Terms of Service](https://console.sakana.ai/terms-of-service)
and [Privacy Policy](https://console.sakana.ai/privacy-policy).

## 2. Information We Process

**Conversations and agent activity.** Sakana Code processes the messages you enter,
model responses, relevant conversation history, files you attach, and the
results of tools the agent uses. Depending on the task, those results may
include content from your workspace, command output, or screenshots. Opening a
project does not, by itself, send its files to a model.

**Information stored on your device.** Sakana Code stores projects, conversations,
settings, a random installation identifier (`install_id`), and application logs
on your device. Your API key is stored either
in your operating system's credential store or in a credentials file in the
Sakana Code configuration folder, depending on your version of Sakana Code. That file is
protected by your device's file permissions rather than by separate
encryption. If you connect Google Drive, the access tokens are stored only in
your operating system's credential store.

**Usage data and response ratings (desktop app).** Usage data sharing is off by
default. When it is enabled, the Sakana Code desktop app sends usage events to
Sakana AI to help us understand reliability and improve the app. Usage events
include the random installation identifier, app version, operating system,
session identifier, built-in provider/model/effort identifiers, turn and
compaction outcomes, durations, token and tool-call counts, error types, and
which app actions were invoked. You can change your
preference in Settings → General (**Usage data**). Whether or not usage data
sharing is enabled, when you click a thumbs-up or thumbs-down button on a
response, the desktop app sends your rating together with the session and
response identifiers, provider, model, and reasoning effort. Usage events and
response ratings never include the contents of your conversations, file names
or file contents, tool arguments, or commands run by the agent. The Sakana
Code CLI does not send usage telemetry.

**Sign-in information.** When you sign in, Sakana Code opens the Sakana AI console to
obtain an API key and stores the key on your device. The console and your
account are governed by the [API Terms of Service](https://console.sakana.ai/terms-of-service)
and [API Privacy Policy](https://console.sakana.ai/privacy-policy).

**Support requests.** When you submit a request through Contact Us in Settings,
Sakana Code sends your email address, subject, and message to Sakana AI Support.
Diagnostic information is included by default, and you can choose not to
include it before submitting. Diagnostic information consists of the app
version, build ID, operating-system and WebView versions, CPU architecture,
language, theme, and whether an API key is configured. It never includes the
API key itself.

If recent application logs are available, Contact Us includes a short excerpt
by default when you submit a request. Before submitting, you can preview the
excerpt with **Show application log** or exclude it by unchecking **Include
recent application logs**. We use the excerpt to help investigate and respond
to your request.

## 3. How Information Is Shared and Used

**Model requests.** By default, Sakana Code sends your message, together with the
conversation, file, and tool context relevant to your request, to the Sakana
AI model API to generate a response. Under the
[API Terms of Service](https://console.sakana.ai/terms-of-service) and
[API Privacy Policy](https://console.sakana.ai/privacy-policy), Sakana AI may by
default use inputs and outputs sent to the Sakana AI model API (including local
file content or Google Drive content included in a model request) to train and
improve its models, and human reviewers may review that content as described in
those terms. You may opt out of training use in your Sakana AI account settings
(accessible from Settings → General → **Model training** in the desktop app) as
described in those terms; opting out does not reverse earlier use. If you
configure the Sakana Code CLI to use another model provider, your requests are
sent to that provider and are governed by its privacy practices.

**Google Drive.** Where available, you may connect Google Drive through
Google's authorization process (`https://www.googleapis.com/auth/drive.file`),
which limits Sakana Code's access to the specific files you select in Google's
file picker. Selecting a file does not, by itself, send its contents to a
model. When you send a message with a selected file attached or ask the agent
to read it, Sakana Code retrieves the file and may include its contents in the
model request, which is then handled as described under **Model requests**
above. Sakana Code asks for your approval before making any change to a file in
Google Drive. Google's privacy terms apply to your use of Google services.

**Tools and extensions.** Agent tools may read files or connect to services to
complete your requests. Extensions you install may also connect to external
services. Information sent to those services is governed by their providers'
privacy practices.

**Support, usage data, and updates.** We use support requests and any diagnostic
information you include to respond to your inquiry and resolve problems, and we
use desktop usage data and response ratings to measure reliability and improve
Sakana Code. Sakana Code contacts our software distribution service to check for
and download updates. As with any network request, these services receive
technical information such as your IP address.

## 4. Retention

Information stored by Sakana Code on your device remains there until you delete it
or remove Sakana Code's data. Copies in your own backups may remain. We retain
information received through Sakana Code's support, usage-telemetry, and update
services only for as long as reasonably necessary to respond to inquiries,
operate, evaluate, and secure those services, and comply with applicable legal
obligations. For information received by the Sakana AI model API, see the
[API Privacy Policy](https://console.sakana.ai/privacy-policy). Other model
providers and independently operated connected services retain information
under their own policies.

## 5. Your Choices

You can delete conversations and projects in Sakana Code, manage your **Usage
data** and **Model training** preferences in Settings → General in the desktop
app, choose whether to include diagnostic information in support
requests, and disconnect optional services in Sakana Code or through the
service itself.

Deleting information in Sakana Code does not delete information already sent to a
model provider, Google, an extension's service, or Sakana AI Support. For
information held by the Sakana AI model API, including requests to access or
delete it, see the [API Privacy Policy](https://console.sakana.ai/privacy-policy). For another model provider, see that
provider's privacy policy.

## 6. Security

Information stored by Sakana Code is protected by the security of your device. No
method of storage or transmission is completely secure. Network services that
receive information from Sakana Code may process it in countries other than your
own, as described in their privacy policies.

## 7. Changes to This Privacy Policy

We may update this Privacy Policy from time to time. When we do, we will revise
the “Last updated” date above.

## 8. Contact

For questions about this Privacy Policy or requests to exercise applicable
rights concerning personal information we receive through Sakana Code,
including support requests and diagnostic information, contact us through
Contact Us in Sakana Code's Settings or email
[platform-support@sakana.ai](mailto:platform-support@sakana.ai). Please identify
Sakana Code in your message. For questions about the Sakana AI model API or your
Sakana AI account, see the [API Privacy Policy](https://console.sakana.ai/privacy-policy).
