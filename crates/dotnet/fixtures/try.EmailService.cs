using Microsoft.Extensions.Logging;
using Microsoft.Extensions.Options;
using MimeTypes;
using System.Net.Mail;
using VendorSmart.Core.Common.Configuration;
using VendorSmart.Core.Common.Data;
using VendorSmart.Core.Common.FeatureFlag;
using VendorSmart.Core.Common.Responses;

namespace VendorSmart.Core.Common.Email;

public class EmailService(
    ILogger<EmailService> logger,
    IOptionsSnapshot<EmailClientConfiguration> emailConfigurationSnapshot,
    IFeatureFlagService featureFlagService,
    ISuppressionsStatusHandler suppressionsStatusHandler) : IEmailService
{
    private readonly ILogger<EmailService> _logger = logger;
    private readonly IFeatureFlagService _featureFlagService = featureFlagService;
    private readonly ISuppressionsStatusHandler _suppressionsStatusHandler = suppressionsStatusHandler;
    private readonly EmailClientConfiguration _emailConfiguration = emailConfigurationSnapshot.Value;

    public async Task SendMessageAsync(EmailOptions emailOptions)
    {
        await SendAsync(emailOptions);
    }

    public async Task<bool> SendMessageAsync(string to, string subject, string body, byte[] attachment = null, string fileName = null, string sendAsBccTo = null)
    {
        return await SendAsync(new EmailOptions() {
            To = to,
            Subject = subject,
            Body = body,
            Attachments = attachment != null && fileName != null ? new List<EmailAttachment>()
            {
                new()
                {
                    Content = new MemoryStream(attachment),
                    FileName = fileName
                }
            } : null,
            SendAsBccTo = sendAsBccTo
        });
    }

    public async Task<bool> SendMessageAsync(string to, string subject, string body, Stream attachment, string fileName)
    {
        return await SendAsync(new EmailOptions() {
            To = to,
            Subject = subject,
            Body = body,
            Attachments = attachment != null && fileName != null ? new List<EmailAttachment>()
            {
                new()
                {
                    Content = attachment,
                    FileName = fileName
                }
            } : null,
            SendAsBccTo = null
        });
    }

    /// <summary>
    /// Returns false instead of throwing when SES rejects the message for exceeding the account's send rate.
    /// </summary>
    public async Task<bool> TrySendMessageAsync(string to, string subject, string body)
    {
        try
        {
            return await SendMessageAsync(to, subject, body);
        }
        catch (SmtpException exception) when (IsThrottled(exception))
        {
            _logger.LogWarning(exception, "Email to {To} was throttled by the mail server and was not sent", to);
            return false;
        }
    }

    private static bool IsThrottled(SmtpException exception)
    {
        return exception.StatusCode == SmtpStatusCode.ClientNotPermitted
            && exception.Message.Contains("Throttling", StringComparison.OrdinalIgnoreCase);
    }

    private async Task<bool> SendAsync(EmailOptions emailOptions)
    {
        if (await _featureFlagService.IsEnabled(FeatureFlags.DisableEmailSending))
        {
            return false;
        }

        _logger.LogInformation("Sending email to {EmailOptionsTo}", emailOptions.To);

        CleanTo(emailOptions.To, out var list);
        if (list == null)
        {
            _logger.LogInformation("No emails to send to. Skipping email sending.");
        }

        _logger.LogInformation("Checking for suppressed emails.");

        var suppression = await _suppressionsStatusHandler.Execute(list);

        if (suppression.HasSuppressedEmails)
        {
            _logger.LogInformation("Removing suppressed emails from list.");
            RemoveSuppressedEmails(list, suppression);
        }

        if (list == null || list.Count == 0)
        {
            _logger.LogInformation("No emails to send to. Skipping email sending.");
            return false;
        }

        for (var i = 0; i < list.Count; i += 49)
        {
            var recipients = list.Skip(i).Take(49);
            emailOptions.To = string.Join(", ", recipients);
            await SendMessageWithAttachmentsAsync(emailOptions);
        }

        return true;
    }

    private void RemoveSuppressedEmails(List<string> emails, EmailSuppressionsResponse suppression)
    {
        suppression.SuppressedEmails.ForEach(e => {
            _logger.LogInformation("Removing suppressed email {SuppressedEmail} from sending list", e);
            emails.Remove(e);
        });
    }

    private string SetDefaultVariables(string emailOptionsBody)
    {
        return emailOptionsBody
            .Replace("{{SUPPORT_ACCOUNT}}", _emailConfiguration.SupportAddress)
            .Replace("{SUPPORT_ACCOUNT}", _emailConfiguration.SupportAddress)
            .Replace("{{BIDDESK_ACCOUNT}}", _emailConfiguration.BiddeskAddress)
            .Replace("{BIDDESK_ACCOUNT}", _emailConfiguration.BiddeskAddress);
    }

    private async Task SendMessageWithAttachmentsAsync(EmailOptions options)
    {
        if (options == null)
        {
            throw new NullReferenceException("Email options cannot be null");
        }

        CleanTo(options.To, out var emailsSplit);
        CleanTo(options.SendAsBccTo, out var bccEmailsSplit);

        options.Body = SetDefaultVariables(options.Body);

        //Skip empty senders
        if (emailsSplit == null || emailsSplit.Count == 0)
        {
            return;
        }

        using var client = new SmtpClient(_emailConfiguration.Host, _emailConfiguration.Port);
        var noReplyAddress = _emailConfiguration.NoReplyAddress;

        client.Credentials = new System.Net.NetworkCredential(_emailConfiguration.Username, _emailConfiguration.Password);
        client.EnableSsl = _emailConfiguration.UseSSL;

        var message = new MailMessage() {
            Subject = options.Subject,
            Body = options.Body,
            IsBodyHtml = true,
            From = new MailAddress(noReplyAddress),
        };

        if (options.SendAsBccTo is not null)
        {
            foreach (var item in bccEmailsSplit)
            {
                message.Bcc.Add(new MailAddress(item));
            }
        }

        foreach (var item in emailsSplit)
        {
            message.To.Add(new MailAddress(item));
        }

        try
        {
            if (options.Attachments != null && options.Attachments.Count > 0)
            {
                _logger.LogInformation("Adding attachments to email.");
                foreach (var attachment in options.Attachments)
                {
                    var attach = new Attachment(attachment.Content, GetContentType(attachment.FileName));
                    attach.ContentDisposition.FileName = attachment.FileName;

                    message.Attachments.Add(attach);
                }
            }

            await client.SendMailAsync(message);
        }
        finally
        {
            foreach (var attachment in options.Attachments?.Select(a => a.Content) ?? [])
            {
                try
                {
                    await attachment.DisposeAsync();
                }
                catch (Exception e)
                {
                    _logger.LogError(e, "Error disposing attachment");
                }
            }
        }
    }

    private System.Net.Mime.ContentType GetContentType(string fileName)
    {
        var extension = Path.GetExtension(fileName);
        if (MimeTypeMap.TryGetMimeType(extension, out var mimeType))
        {
            return new System.Net.Mime.ContentType(mimeType);
        }
        return new System.Net.Mime.ContentType(System.Net.Mime.MediaTypeNames.Application.Octet);
    }

    public static bool CanSendTo(string to)
    {
        CleanTo(to, out var recipients);

        return recipients is { Count: > 0 } && recipients.All(recipient => MailAddress.TryCreate(recipient, out _));
    }

    private static void CleanTo(string to, out List<string> list)
    {
        if (string.IsNullOrEmpty(to))
        {
            list = null;
            return;
        }

        list = to.ToLower()
                .Replace(" ", "")
                .Split(',')
                .Where(s => !string.IsNullOrWhiteSpace(s))
                .Distinct(new EmailCleaner())
                .ToList();
    }
}

internal class EmailCleaner : IEqualityComparer<string>
{
    public bool Equals(string x, string y)
    {
        return x.Trim().Equals(y.Trim(), StringComparison.InvariantCultureIgnoreCase);
    }

    public int GetHashCode(string obj)
    {
        return obj == null ? 0 : obj.GetHashCode();
    }
}

public class EmailOptions
{
    public string To { get; set; }

    public string Body { get; set; }

    public string Subject { get; set; }

    public string SendAsBccTo { get; set; }

    public IReadOnlyList<EmailAttachment> Attachments { get; set; }
}

public class EmailAttachment
{
    public string FileName { get; set; }
    public Stream Content { get; set; }
}
