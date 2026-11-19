using Microsoft.AspNetCore.Authorization;
using Microsoft.AspNetCore.Mvc;
using Microsoft.Extensions.Logging;
using VendorSmart.Core.Vetting.UseCases.ComplianceDocuments;
using VendorSmart.Core.Vetting.UseCases.ComplianceDocumentUpload;
using VendorSmart.Core.Vetting.UseCases.ComplianceDocumentVerificationItem;
using VendorSmart.Core.Vetting.UseCases.TicketDetails;
using VendorSmart.Core.Vetting.UseCases.TicketDocumentExpirationDate;
using VendorSmart.Core.Vetting.UseCases.TicketDocumentStatusChange;

namespace VendorSmart.Core.Vetting.Endpoints;

[Authorize]
[ApiController]
[Route("api/v1/compliance-documents")]
public class ComplianceDocumentsController(ILogger<ComplianceDocumentsController> logger) : ControllerBase
{
    private readonly ILogger<ComplianceDocumentsController> _logger = logger;

    /// <summary>
    /// Search compliance documents.
    /// </summary>
    /// <returns></returns>
    [HttpGet]
    public async Task<VsApiResult<Page<ComplianceDocumentView>>> SearchDocuments(
        [FromQuery] ListComplianceDocumentsQuery query,
        [FromServices] ListComplianceDocumentsQueryHandler handler
    )
    {
        _logger.LogInformation("Searching compliance documents");
        return await handler.Handle(query);
    }

    /// <summary>
    /// Search compliance documents.
    /// </summary>
    /// <returns></returns>
    [HttpGet("{complianceDocumentId:long}")]
    public async Task<VsApiResult<ComplianceDocumentView>> GetDocumentById(
        [FromRoute] long complianceDocumentId,
        [FromServices] GetComplianceDocumentQueryHandler handler
    )
    {
        _logger.LogInformation("Searching compliance documents");
        return await handler.Handle(complianceDocumentId);
    }

    /// <summary>
    /// Uploads a new document on the ticket and vendor document requirement.
    /// </summary>
    /// <param name="request"></param>
    /// <param name="handler"></param>
    /// <returns></returns>
    [HttpPost]
    [ProducesResponseType(typeof(TicketComplianceDocumentView), 200)]
    public async Task<VsApiResult<DocumentOperationResult>> UploadDocument(
        [FromBody] UploadComplianceDocumentCommand request,
        [FromServices] UploadDocumentCommandHandler handler
    )
    {
        _logger.LogInformation("Uploading document for ticket {ticketUuid} and requirement {requirementUuid} [{request}]", request.TicketUuid, request.DocumentRequirementUuid, request);
        return await handler.Handle(request);
    }

    /// <summary>
    /// Updates the document verification items.
    /// </summary>
    /// <param name="complianceDocumentId"></param>
    /// <param name="verificationItemUuid"></param>
    /// <param name="request"></param>
    /// <param name="handler"></param>
    /// <returns></returns>
    [HttpPut("{complianceDocumentId:long}/verification-items/{verificationItemUuid:guid}")]
    public async Task<VsApiResult<None>> UpdateVerificationItem(
        [FromRoute] long complianceDocumentId,
        [FromRoute] Guid verificationItemUuid,
        [FromBody] UpdateVerificationItemRequest request,
        [FromServices] UpdateVerificationItemCommandHandler handler
    )
    {
        return await handler.Handle(new UpdateVerificationItemCommand {
            ComplianceDocumentId = complianceDocumentId,
            VerificationItemUuid = verificationItemUuid,
            Checked = request.Checked,
        });
    }

    /// <summary>
    /// Updates the document verification items.
    /// </summary>
    /// <param name="complianceDocumentId"></param>
    /// <param name="request"></param>
    /// <param name="handler"></param>
    /// <returns></returns>
    [HttpPut("{complianceDocumentId:long}/verification-items")]
    public async Task<VsApiResult<None>> UpdateComplianceDocumentVerification(
        [FromRoute] long complianceDocumentId,
        [FromBody] UpdateComplianceDocumentVerificationRequest request,
        [FromServices] UpdateVerificationItemCommandHandler handler
    )
    {
        return await handler.Handle(new UpdateComplianceDocumentVerificationCommand {
            ComplianceDocumentId = complianceDocumentId,
            VerificationItems = request.VerificationItems
        });
    }

    /// <summary>
    /// Changes the document status via a ticket.
    /// The Status can be Approved, Rejected, Archived.
    /// </summary>
    /// <param name="complianceDocumentId"></param>
    /// <param name="request"></param>
    /// <param name="handler"></param>
    /// <returns></returns>
    [HttpPut("{complianceDocumentId:long}/status")]
    public async Task<VsApiResult<DocumentOperationResult>> ChangeDocumentStatus(
        [FromRoute] long complianceDocumentId,
        [FromBody] ChangeDocumentStatusRequest request,
        [FromServices] ChangeDocumentStatusCommandHandler handler
    )
    {
        _logger.LogInformation("Change document {complianceDocumentId} status for ticket {ticketUuid} to {status}", complianceDocumentId, request.TicketUuid, request.Status);
        return await handler.Handle(new ChangeDocumentStatusCommand {
            TicketUuid = request.TicketUuid,
            ComplianceDocumentId = complianceDocumentId,
            Status = request.Status,
            Reason = request.Reason
        });
    }

    [HttpPatch]
    public async Task<VsApiResult<None>> PatchDocumentList(
        [FromBody] List<PatchComplianceDocumentRequest> patches,
        [FromServices] PatchComplianceDocumentsCommandHandler handler
    )
    {
        return await handler.Handle(patches);
    }

    /// <summary>
    /// Changes the document expiration via a ticket.
    /// </summary>
    /// <param name="complianceDocumentId"></param>
    /// <param name="request"></param>
    /// <param name="handler"></param>
    /// <returns></returns>
    [HttpPut("{complianceDocumentId:long}/expiration-date")]
    public async Task<VsApiResult<None>> ChangeDocumentExpirationDate(
        [FromRoute] long complianceDocumentId,
        [FromBody] UpdateTicketDocumentExpirationDateRequest request,
        [FromServices] UpdateTicketDocumentExpirationDateCommandHandler handler
    )
    {
        _logger.LogInformation("Change document {complianceDocumentId} expiration date for ticket {ticketUuid} to {expirationDate}", complianceDocumentId, request.TicketUuid, request.ExpirationDate);
        return await handler.Handle(new UpdateTicketDocumentExpirationDateCommand {
            ComplianceDocumentId = complianceDocumentId,
            TicketUuid = request.TicketUuid,
            ExpirationDate = request.ExpirationDate
        });
    }


    [HttpDelete("{id:long}")]
    [ProducesResponseType(204)]
    public async Task<VsApiResult<None>> DeleteComplianceDocument(
        [FromRoute] long id,
        [FromServices] DeleteComplianceDocumentCommandHandler handler)
    {
        return await handler.Handle(id);
    }

    [HttpPost("digital-w9")]
    [ProducesResponseType(typeof(DocumentOperationResult), 200)]
    public async Task<VsApiResult<DocumentOperationResult>> CreateDigitalW9(
        [FromBody] CreateDigitalW9Command request,
        [FromServices] CreateDigitalW9CommandHandler handler
    )
    {
        request.IpAddress = HttpContext.Connection.RemoteIpAddress?.ToString();
        request.UserAgent = HttpContext.Request.Headers["User-Agent"].ToString();
        _logger.LogInformation("Creating digital W9 {VendorUuid} [{request}]", request.VendorUuid, request);
        return await handler.Execute(request);
    }
}
